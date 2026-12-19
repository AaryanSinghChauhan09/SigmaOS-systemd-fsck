// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use systemd_fsck::{fsck_argv, fsck_supported, FsckMode};

#[test]
fn fsck_supports_ext4_and_builds_argv() {
    // Arrange & Act
    let supported = fsck_supported("ext4");
    let argv = fsck_argv("/dev/sda1", "ext4", FsckMode::CheckOnly);

    // Assert
    assert!(supported);
    assert!(argv.is_some());
    assert!(!fsck_supported("bogus-fs-xyz"));
}
