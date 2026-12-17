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

//! Shared entry point for opening a BMC's Redfish `ServiceRoot`.

use std::sync::Arc;

use nv_redfish::ServiceRoot;
use nv_redfish::core::Bmc;

/// Vendor string reported by ASUS GPU host BMCs (AMI-based firmware).
const ASUSTEK_VENDOR: &str = "ASUSTek COMPUTER INC.";

/// Whether this endpoint must avoid `$expand` and fetch members individually.
fn should_restrict_expand<B: Bmc>(root: &ServiceRoot<B>) -> bool {
    // ASUS GB300 uses the same AMI firmware family as the supported GB300
    // platforms, but advertises itself as ASUSTek rather than AMI. Its
    // `$expand`ed collection members (Systems, Chassis) omit required fields
    // such as `Id`, which fails decoding of the whole collection. Standalone
    // member GETs are complete, so those must be used instead.
    // The firmware may pad the vendor with trailing spaces.
    root.vendor()
        .is_some_and(|vendor| vendor.into_inner().trim() == ASUSTEK_VENDOR)
}

/// Fetches the `ServiceRoot` and applies per-vendor `$expand` restrictions.
///
/// Every collector must obtain its root through this function so the
/// restriction applies to all collections reached from it.
pub(crate) async fn open<B: Bmc>(bmc: Arc<B>) -> Result<ServiceRoot<B>, nv_redfish::Error<B>> {
    let root = ServiceRoot::new(bmc).await?;
    if should_restrict_expand(&root) {
        Ok(root.restrict_expand())
    } else {
        Ok(root)
    }
}
