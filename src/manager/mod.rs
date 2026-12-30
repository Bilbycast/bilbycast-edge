// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Manager client module.
//!
//! When enabled, bilbycast-edge maintains a persistent WebSocket connection
//! to a bilbycast-manager instance. This allows centralized monitoring and
//! configuration of edge nodes even when they are behind NAT/firewalls.
//!
//! The edge node initiates the outbound connection, so no inbound ports are needed.

pub mod client;
pub mod config;
pub mod events;
pub mod link_state;
pub(crate) mod link;

pub use config::ManagerConfig;
pub use events::event_channel;
