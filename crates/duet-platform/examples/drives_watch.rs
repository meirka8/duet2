// SPDX-License-Identifier: MIT
//! Print the drive list and every change to it, with the time since the
//! previous change -- the manual check for T-6.1.14's "a USB stick shows
//! within 1 s" until the drive bar (B18) exists:
//!
//! ```text
//! cargo run -p duet-platform --example drives_watch
//! # plug a stick in; or, without hardware:
//! udisksctl loop-setup -f some.img     # then: udisksctl mount -b /dev/loopN
//! ```

use std::time::Instant;

use duet_platform::mounts::{Drives, DrivesConfig, DrivesSnapshot};

fn print(snap: &DrivesSnapshot) {
    println!("udisks: {:?}   mounts: {:?}", snap.udisks, snap.mounts);
    for v in &snap.volumes {
        let mp = v
            .mount_point()
            .map_or_else(|| "-".to_owned(), |p| p.display().to_string());
        println!(
            "  {:<12} {:<28} {:<10} {:<40} {:?}",
            format!("{:?}", v.kind),
            v.label,
            v.fs_type.as_deref().unwrap_or("-"),
            mp,
            v.actions
        );
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let drives = Drives::start(&tokio::runtime::Handle::current(), DrivesConfig::default());
    let mut sub = drives.subscribe();
    let mut last = Instant::now();
    print(&sub.current());
    while let Some(snap) = sub.changed().await {
        println!("--- change after {:?}", last.elapsed());
        last = Instant::now();
        print(&snap);
    }
}
