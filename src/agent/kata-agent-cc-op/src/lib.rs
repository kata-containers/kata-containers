// Copyright (c) 2026 IBM Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

#[cfg(feature = "cc-op")]
pub use cc_op::{
    get_init_crypto, init_ccop, is_agent_private_key_set, is_ccop_set,
    processors, set_agent_private_key, set_random_bytes, verify_ccop_args, CryptoRunData,
    CCOP_OUTPUT_OVERHEAD,
};
