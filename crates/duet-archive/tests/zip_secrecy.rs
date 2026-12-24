// SPDX-License-Identifier: MIT
//! No password in logs, `Debug` output or errors (T-6.1.3).
//!
//! Alone in its test binary: `tracing` caches, per call site, whether the
//! first thread to reach it had a subscriber, so another test running in
//! the same process could switch off the lines this one captures.

mod common;
mod zip_crypto_support;
mod zip_support;

use std::io::Write;
use std::sync::{Arc, Mutex};

use duet_vfs::mount::Secret;
use zip_crypto_support::*;
use zip_support::*;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn no_password_in_logs_debug_output_or_errors() {
    let log = Log::default();
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
        .with_writer(move || sink.clone())
        .finish();
    let mut shown = String::new();
    // Current-thread runtime, so everything logs through `subscriber`.
    tracing::subscriber::with_default(subscriber, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for f in ["7z_aes256_stored.zip", "7z_zipcrypto_stored.zip"] {
                let mut z = fixture(f);
                let at = data_range(&z, "mid.bin").end - 20;
                z[at] ^= 1;
                let o = Opened::new(&z);
                o.password("hunter2-wrong");
                let e = o.open_err("small.txt").await;
                shown += &format!("{e} {e:?}");
                o.password(PASSWORD);
                o.read("small.txt").await.unwrap();
                shown += &format!("{:?} {:?}", o.cache, o.w.table);
                let options = duet_vfs::mount::MountOptions {
                    secrets: Some(Arc::new(o.cache.clone())),
                    ..Default::default()
                };
                shown += &format!("{options:?} {:?}", Secret::from_slice(b"hunter2-wrong"));
                let e = o.read("mid.bin").await.unwrap_err();
                shown += &format!("{e} {e:?}");
            }
        });
    });
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("password dropped"), "the log was captured");
    for text in [&log, &shown] {
        assert!(!text.contains("hunter2"), "{text}");
        // As a byte list, too.
        assert!(!text.contains("104, 117, 110, 116"), "{text}");
        // "wrong password or damaged" is the message, not the secret.
        let rest = text
            .replace("wrong password or damaged", "")
            .replace("password dropped", "")
            .replace("PasswordCache", "")
            .replace("BadPassword", "")
            .replace("the password is wrong", "")
            .replace("the password does not open", "");
        assert!(!rest.contains(PASSWORD), "{rest}");
    }
}
