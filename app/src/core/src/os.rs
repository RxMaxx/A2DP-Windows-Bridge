//! What the core takes from the system (os-api), handed in from os-host

use std::sync::Arc;

/// The first step of every mode of this program (and of its tests that use
/// the core), before anything uses the core or the crates below it
pub(crate) fn install() {
    bluecaster_core::os_hooks::install(Arc::new(host()));
    // The service and the processes it starts for a second adapter
    #[cfg(windows)]
    if win_sys::pipe::current_user_sid().is_ok_and(|s| s == win_sys::acl::SYSTEM_SID) {
        use_signed_firmware();
    }
}

/// The service takes a driver's firmware by its content only: what a signed
/// driver package installed, or a file BlueCaster itself downloads
#[cfg(windows)]
pub(crate) fn use_signed_firmware() {
    bt_chips::driver_files::use_only(signed_firmware);
}

#[cfg(windows)]
fn signed_firmware(path: &std::path::Path) -> Option<Vec<u8>> {
    match win_sys::catalog::read_signed(path) {
        Ok(Some(data)) => Some(data),
        Ok(None) => std::fs::read(path).ok().filter(|d| bluecaster_core::firmware::is_download(d)),
        Err(e) => {
            tracing::warn!("driver files: the signature of one cannot be checked ({})", e.kind());
            None
        }
    }
}

/// The system this program runs on
#[cfg(any(windows, not(test)))]
pub(crate) fn host() -> os_host::HostOs {
    os_host::HostOs {}
}

/// Off Windows the unit tests run on the stand-in. Pairing files written on
/// the real system would leave a key in the user's keystore under the app's
/// own name. macOS ties the key to the program that made it, so the app would
/// then have to ask the user for access to it.
#[cfg(all(test, not(windows)))]
pub(crate) fn host() -> os_api::fake::FakeOs {
    os_api::fake::FakeOs::default()
}

#[cfg(all(test, not(windows)))]
mod stand_in_tests {
    #[test]
    fn the_tests_leave_the_users_keystore_alone() {
        super::install();
        let dir = std::env::temp_dir().join(format!("bluecaster-os-test-{}", std::process::id()));
        let file = dir.join("keys");
        bt_store::link_keys::store(&file, &[1, 2, 3, 4, 5, 6], &[7; 16], 4);
        // The stand-in's mark. The real system writes KEYSTORE_MAGIC, or plain
        // text without a keystore.
        assert!(std::fs::read(&file).unwrap().starts_with(os_api::secrets::MAGIC.as_slice()));
        assert!(crate::system::dpapi::read_secret(&file).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, windows))]
mod tests {
    /// Both cores of classic surround compare these times
    #[test]
    fn the_clicks_run_on_the_clock_every_process_shares() {
        super::install();
        for _ in 0..100 {
            let before = win_sys::perf::steady_us();
            let now = pipeline::clicks::now_us();
            let after = win_sys::perf::steady_us();
            // The two reads the clocks were tied by are a moment apart
            assert!(before <= now + 50 && now <= after + 50, "{before} {now} {after}");
        }
    }
}

#[cfg(all(test, windows))]
mod firmware_tests {
    use super::*;

    /// The Bluetooth firmware that Windows' own drivers and this PC's
    /// packages hold is accepted, the same with a byte more is not
    #[test]
    fn firmware_of_an_installed_driver_is_accepted_and_a_changed_one_is_not() {
        let store = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\DriverStore\FileRepository");
        let copy = std::env::temp_dir().join(format!("bc-signed-firmware-{}.bin", std::process::id()));
        let mut found = 0;
        for package in std::fs::read_dir(store).unwrap().flatten() {
            let name = package.file_name().to_string_lossy().to_lowercase();
            // Vendors' Bluetooth drivers, and one that every Windows has
            if !["ibtusb", "mtkbt", "rtkfilter", "rtkbt", "qcbt", "bth.inf"].iter().any(|p| name.starts_with(p)) {
                continue;
            }
            for file in std::fs::read_dir(package.path()).into_iter().flatten().flatten().map(|e| e.path()) {
                let kind = file.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                if !["sys", "dat", "bin", "hcd"].contains(&kind.as_str()) {
                    continue;
                }
                assert!(signed_firmware(&file).is_some(), "{}", file.display());
                let mut data = std::fs::read(&file).unwrap();
                data.push(1);
                std::fs::write(&copy, &data).unwrap();
                assert!(signed_firmware(&copy).is_none(), "{}", file.display());
                found += 1;
            }
        }
        println!("{found} files");
        assert!(found > 0);
        let _ = std::fs::remove_file(&copy);
    }
}
