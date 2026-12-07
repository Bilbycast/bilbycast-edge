// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The release contract the upgrade preflight relies on.
//!
//! A node installs a release only if the new binary, run once as
//! `bilbycast-edge --help` from the staging directory, exits 0 within
//! `upgrade::apply::PREFLIGHT_TIMEOUT` (`src/upgrade/apply.rs`,
//! `PREFLIGHT_ARGS`). So every release must keep answering `--help` with 0,
//! and do nothing before it: `Cli::parse()` comes first in `real_main`, ahead
//! of the config load, the boot watchdog and the manager link. A release that
//! broke this would be refused by every node that runs the check, and each
//! would have to be moved by hand; nothing else in CI would notice, since the
//! release workflow's own run of the binary is `--print-capabilities`.
//!
//! Run as the preflight runs it, and less: no environment at all, stdin and
//! stdout `/dev/null`, from an empty directory that must stay empty.

use std::process::{Command, Stdio};

#[test]
fn help_exits_zero_and_touches_nothing() {
    let cwd = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bilbycast-edge"))
        .arg("--help")
        .env_clear()
        .current_dir(cwd.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run bilbycast-edge --help");
    assert!(
        output.status.success(),
        "`bilbycast-edge --help` exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let written: Vec<_> = std::fs::read_dir(cwd.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(written.is_empty(), "`--help` wrote {written:?} in its working directory");
}
