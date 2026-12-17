/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::sync::Arc;

use carbide_uuid::rack::RackId;
use nv_redfish::core::Bmc;

use crate::HealthError;
use crate::endpoint::{BmcEndpoint, EndpointMetadata};

struct SystemIdentity {
    id: String,
    uuid: Option<uuid::Uuid>,
    bios_version: Option<String>,
}

fn select_primary_system(systems: &[SystemIdentity]) -> Option<&SystemIdentity> {
    systems
        .iter()
        .find(|system| {
            system
                .bios_version
                .as_deref()
                .is_some_and(|version| !version.trim().is_empty())
        })
        .or_else(|| systems.first())
}

/// Reads the system collection through the shared `ServiceRoot` entry point and
/// selects the primary system's UUID.
async fn resolve_primary_system_uuid<B: Bmc + 'static>(
    bmc: Arc<B>,
    addr: &impl std::fmt::Debug,
    rack_id: Option<&RackId>,
) -> Result<Option<uuid::Uuid>, HealthError> {
    let root = crate::service_root::open(bmc).await?;
    let Some(systems) = root.systems().await? else {
        tracing::warn!(
            bmc_address = ?addr,
            rack_id = rack_id.map(tracing::field::display),
            "BMC does not expose a ComputerSystem collection"
        );
        return Ok(None);
    };
    let systems = systems.members().await?;
    let identities: Vec<SystemIdentity> = systems
        .iter()
        .map(|system| {
            let raw = system.raw();
            SystemIdentity {
                id: raw.id.clone(),
                uuid: raw.uuid.flatten(),
                bios_version: raw.bios_version.clone().flatten(),
            }
        })
        .collect();
    let Some(primary) = select_primary_system(&identities) else {
        tracing::warn!(
            bmc_address = ?addr,
            rack_id = rack_id.map(tracing::field::display),
            "BMC exposes an empty ComputerSystem collection"
        );
        return Ok(None);
    };
    if primary.uuid.is_none() {
        tracing::warn!(
            bmc_address = ?addr,
            system_id = %primary.id,
            rack_id = rack_id.map(tracing::field::display),
            "Primary ComputerSystem does not expose a UUID"
        );
    }
    Ok(primary.uuid)
}

/// Resolves the primary ComputerSystem UUID when it is not already known.
///
/// A system with a non-empty BIOS version is preferred because BMCs may expose
/// auxiliary systems alongside the host. When no system has BIOS metadata, the
/// first collection member is used.
pub(super) async fn ensure_primary_system_uuid(endpoint: &BmcEndpoint) -> Result<(), HealthError> {
    let Some(EndpointMetadata::Machine(machine)) = endpoint.metadata.as_ref() else {
        return Ok(());
    };

    machine
        .system_uuid
        .get_or_try_init(|| async {
            resolve_primary_system_uuid(
                endpoint.bmc().clone(),
                &endpoint.addr,
                endpoint.rack_id.as_ref(),
            )
            .await
        })
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST_UUID: uuid::Uuid = uuid::uuid!("11111111-1111-1111-1111-111111111111");
    const BIOS_UUID: uuid::Uuid = uuid::uuid!("22222222-2222-2222-2222-222222222222");

    #[test]
    fn primary_system_prefers_first_system_with_bios() {
        let systems = [
            SystemIdentity {
                id: "auxiliary".to_string(),
                uuid: Some(FIRST_UUID),
                bios_version: None,
            },
            SystemIdentity {
                id: "host".to_string(),
                uuid: Some(BIOS_UUID),
                bios_version: Some("1.2.3".to_string()),
            },
        ];

        let primary = select_primary_system(&systems).expect("primary system");

        assert_eq!(primary.id, "host");
        assert_eq!(primary.uuid, Some(BIOS_UUID));
    }

    #[test]
    fn primary_system_falls_back_to_first_member() {
        let systems = [
            SystemIdentity {
                id: "first".to_string(),
                uuid: Some(FIRST_UUID),
                bios_version: None,
            },
            SystemIdentity {
                id: "second".to_string(),
                uuid: Some(BIOS_UUID),
                bios_version: Some("  ".to_string()),
            },
        ];

        let primary = select_primary_system(&systems).expect("primary system");

        assert_eq!(primary.id, "first");
        assert_eq!(primary.uuid, Some(FIRST_UUID));
    }

    #[test]
    fn primary_system_prefers_host_bios_over_auxiliary_uuid() {
        let systems = [
            SystemIdentity {
                id: "HGX_Baseboard".to_string(),
                uuid: Some(FIRST_UUID),
                bios_version: None,
            },
            SystemIdentity {
                id: "host".to_string(),
                uuid: None,
                bios_version: Some("1.2.3".to_string()),
            },
        ];

        let primary = select_primary_system(&systems).expect("primary system");

        assert_eq!(primary.id, "host");
        assert_eq!(primary.uuid, None);
    }

    #[test]
    fn primary_system_is_absent_for_empty_collection() {
        assert!(select_primary_system(&[]).is_none());
    }

    /// Mock BMC reproducing the AMI firmware quirk: `$expand` on the Systems
    /// collection truncates the second member to `@odata.id` and `Name`, while
    /// standalone member GETs are complete.
    mod expand_quirk {
        use axum::Router;
        use axum::extract::OriginalUri;
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;
        use bmc_mock::test_support::axum_http_client::AxumRouterHttpClient;
        use nv_redfish::bmc_http::{BmcCredentials, CacheSettings, HttpBmc};
        use serde_json::{Value, json};
        use url::Url;

        use super::*;

        const SYSTEMS: &str = "/redfish/v1/Systems";
        const HOST: &str = "/redfish/v1/Systems/System_0";
        const BASEBOARD: &str = "/redfish/v1/Systems/HGX_Baseboard_0";
        const HOST_UUID: uuid::Uuid = uuid::uuid!("33333333-3333-3333-3333-333333333333");

        fn system(path: &str, id: &str, uuid: uuid::Uuid, bios: Option<&str>) -> Value {
            let mut value = json!({
                "@odata.id": path,
                "@odata.type": "#ComputerSystem.v1_16_0.ComputerSystem",
                "Id": id,
                "Name": id,
                "UUID": uuid.to_string(),
            });
            if let Some(bios) = bios {
                value["BiosVersion"] = json!(bios);
            }
            value
        }

        fn service_root(vendor: &str) -> Value {
            json!({
                "@odata.id": "/redfish/v1",
                "@odata.type": "#ServiceRoot.v1_15_0.ServiceRoot",
                "Id": "RootService",
                "Name": "Root Service",
                "Vendor": vendor,
                "Links": { "Sessions": { "@odata.id": "/redfish/v1/SessionService/Sessions" } },
                "Systems": { "@odata.id": SYSTEMS },
                "ProtocolFeaturesSupported": {
                    "ExpandQuery": {
                        "ExpandAll": true,
                        "Levels": true,
                        "Links": true,
                        "MaxLevels": 6,
                        "NoLinks": true
                    }
                }
            })
        }

        async fn respond(vendor: String, OriginalUri(uri): OriginalUri) -> Response {
            let expanded = uri.query().is_some_and(|query| query.contains("expand"));
            let host = system(HOST, "System_0", HOST_UUID, Some("1.0"));
            let body = match uri.path() {
                "/redfish/v1" => service_root(&vendor),
                SYSTEMS if expanded => json!({
                    "@odata.id": SYSTEMS,
                    "@odata.type": "#ComputerSystemCollection.ComputerSystemCollection",
                    "Name": "Systems",
                    "Members": [
                        host,
                        { "@odata.id": BASEBOARD, "Name": "HGX_Baseboard_0" }
                    ]
                }),
                SYSTEMS => json!({
                    "@odata.id": SYSTEMS,
                    "@odata.type": "#ComputerSystemCollection.ComputerSystemCollection",
                    "Name": "Systems",
                    "Members": [{ "@odata.id": HOST }, { "@odata.id": BASEBOARD }]
                }),
                HOST => host,
                BASEBOARD => system(BASEBOARD, "HGX_Baseboard_0", uuid::Uuid::nil(), None),
                _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
            };
            axum::Json(body).into_response()
        }

        fn bmc(vendor: &str) -> Arc<HttpBmc<AxumRouterHttpClient>> {
            let vendor = vendor.to_string();
            let router =
                Router::new().fallback(get(move |uri: OriginalUri| respond(vendor.clone(), uri)));
            Arc::new(HttpBmc::new(
                AxumRouterHttpClient::new(router),
                Url::parse("https://expand-quirk.local").expect("test URL"),
                BmcCredentials::new("root".to_string(), "password".to_string()),
                CacheSettings::with_capacity(16),
            ))
        }

        #[tokio::test]
        async fn asustek_root_resolves_uuid_without_expand() {
            // Padded, as the firmware reports it.
            let bmc = bmc("ASUSTek COMPUTER INC.           ");

            let root = crate::service_root::open(bmc.clone())
                .await
                .expect("service root");
            let systems = root
                .systems()
                .await
                .expect("systems link")
                .expect("systems collection")
                .members()
                .await
                .expect("members must decode without $expand");
            assert_eq!(systems.len(), 2);

            let uuid = resolve_primary_system_uuid(bmc, &"test", None)
                .await
                .expect("identity must resolve");
            assert_eq!(uuid, Some(HOST_UUID));
        }

        #[tokio::test]
        async fn other_vendor_still_uses_expand() {
            // Control: proves the mock reproduces the failure and that the
            // restriction is gated on the ASUSTek vendor.
            let error = resolve_primary_system_uuid(bmc("Acme"), &"test", None)
                .await
                .expect_err("truncated expanded member must fail decoding");
            assert!(error.to_string().contains("Id"), "{error}");
        }
    }
}
