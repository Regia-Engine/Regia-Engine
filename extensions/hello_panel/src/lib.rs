// SPDX-License-Identifier: MPL-2.0
//! The engine's example editor extension (ADR-9850 (5)): see `hello.rs`.

mod hello;

pub use hello::{HelloCount, HelloGraph, HelloNode, HelloPanel, NODE_KINDS, NODE_SIZE, menu_hits};

regia_framework::extension!(HelloPanel);
