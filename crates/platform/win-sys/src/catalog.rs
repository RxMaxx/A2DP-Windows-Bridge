//! Files that a signed catalog vouches for: what a driver package installs
//! (firmware files too) is listed in its catalog by hash, and Windows keeps
//! the catalogs of the installed packages where only administrators can add
//! one. A file is trusted by its content here, wherever it is and whoever
//! can write to it.
//!
//! The content is read into memory once, and the hash is of those very
//! bytes: a handle that denies writes would not be enough, as a program can
//! still change a file it mapped before.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Cryptography::Catalog::{
    CATALOG_INFO, CryptCATAdminAcquireContext2, CryptCATAdminEnumCatalogFromHash, CryptCATAdminReleaseCatalogContext,
    CryptCATAdminReleaseContext, CryptCATCatalogInfoFromContext,
};
use windows::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_SHA1_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptHash,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_CATALOG_INFO, WINTRUST_DATA, WINTRUST_DATA_0, WTD_CHOICE_CATALOG,
    WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    WinVerifyTrust,
};
use windows::core::{GUID, PCWSTR, w};

/// The catalogs of driver packages and of Windows itself
/// (DRIVER_ACTION_VERIFY)
const DRIVER_CATALOGS: GUID = GUID::from_u128(0xf750e6c3_38ee_11d1_85e5_00c04fc295ee);

/// The largest file read (Intel's and MediaTek's drivers are a few MB)
const MAX_FILE: u64 = 64 << 20;

/// SHA-256 of contents found in a catalog: the screens ask often
static VOUCHED: Mutex<Option<HashSet<Vec<u8>>>> = Mutex::new(None);

/// The content of the file at `path`, when a catalog that Windows trusts
/// lists it; None for a file that none lists. A program (PE) is returned
/// without its own signature at the end, which no hash covers.
pub fn read_signed(path: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)?.take(MAX_FILE + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_FILE {
        return Err(io::Error::from(io::ErrorKind::FileTooLarge));
    }
    if !is_signed(&data)? {
        return Ok(None);
    }
    if let Some(pe) = Pe::of(&data) {
        data.truncate(pe.end);
        data[pe.checksum..pe.checksum + 4].fill(0);
        data[pe.directory..pe.directory + 8].fill(0);
    }
    Ok(Some(data))
}

/// Whether a trusted catalog lists `data`
fn is_signed(data: &[u8]) -> io::Result<bool> {
    let whole = hash(BCRYPT_SHA256_ALG_HANDLE, data)?;
    let known = |v: &Option<HashSet<Vec<u8>>>| v.as_ref().is_some_and(|v| v.contains(&whole));
    if known(&VOUCHED.lock().unwrap_or_else(|e| e.into_inner())) {
        return Ok(true);
    }
    let covered = covered(data);
    // Older packages have SHA-1 catalogs only
    for (name, alg) in [(w!("SHA256"), BCRYPT_SHA256_ALG_HANDLE), (w!("SHA1"), BCRYPT_SHA1_ALG_HANDLE)] {
        if in_catalog(name, &hash(alg, &covered)?)? {
            let mut v = VOUCHED.lock().unwrap_or_else(|e| e.into_inner());
            v.get_or_insert_default().insert(whole);
            return Ok(true);
        }
    }
    Ok(false)
}

/// The parts of a program that its hash leaves out
struct Pe {
    checksum: usize,
    /// The entry of the signature in the data directories
    directory: usize,
    /// Where the signature begins, else the end of the file
    end: usize,
    /// After the signature
    after: usize,
}

impl Pe {
    fn of(data: &[u8]) -> Option<Pe> {
        let u16_at = |at: usize| Some(u16::from_le_bytes(data.get(at..at.checked_add(2)?)?.try_into().ok()?));
        let u32_at = |at: usize| Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize);
        if !data.starts_with(b"MZ") {
            return None;
        }
        let pe = u32_at(0x3C)?;
        if data.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
            return None;
        }
        let optional = pe + 24;
        let directories = match u16_at(optional)? {
            0x10B => optional + 96,
            0x20B => optional + 112,
            _ => return None,
        };
        // The fifth data directory
        let directory = directories + 4 * 8;
        let (at, size) = (u32_at(directory)?, u32_at(directory + 4)?);
        let (end, after) = if at == 0 || size == 0 { (data.len(), data.len()) } else { (at, at.checked_add(size)?) };
        (directory + 8 <= end && after <= data.len()).then_some(Pe { checksum: optional + 64, directory, end, after })
    }
}

/// What the hash in a catalog is of: the whole file, or a program without
/// its checksum and signature
fn covered(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let Some(pe) = Pe::of(data) else { return data.into() };
    let mut out = Vec::with_capacity(data.len() + 8);
    out.extend_from_slice(&data[..pe.checksum]);
    out.extend_from_slice(&data[pe.checksum + 4..pe.directory]);
    out.extend_from_slice(&data[pe.directory + 8..pe.end]);
    out.extend_from_slice(&data[pe.after..]);
    // Filled up to a multiple of 8, as for signing
    out.resize(out.len() + data.len().next_multiple_of(8) - data.len(), 0);
    out.into()
}

fn hash(alg: BCRYPT_ALG_HANDLE, data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; if alg == BCRYPT_SHA1_ALG_HANDLE { 20 } else { 32 }];
    // SAFETY: a pseudo handle; the buffers and their lengths. The output has
    // the algorithm's size.
    unsafe { BCryptHash(alg, None, data, &mut out) }.ok().map_err(io::Error::other)?;
    Ok(out)
}

/// The catalogs of drivers, closed when dropped
struct Admin(isize);

impl Drop for Admin {
    fn drop(&mut self) {
        // SAFETY: the context opened by in_catalog, closed once
        unsafe {
            let _ = CryptCATAdminReleaseContext(self.0, 0);
        }
    }
}

/// Whether a catalog whose signature Windows trusts holds `hash`
fn in_catalog(algorithm: PCWSTR, hash: &[u8]) -> io::Result<bool> {
    let mut admin = 0isize;
    // SAFETY: the out pointer, the GUID and the constant string live for the
    // call
    unsafe { CryptCATAdminAcquireContext2(&mut admin, Some(&DRIVER_CATALOGS), algorithm, None, None) }
        .map_err(io::Error::other)?;
    let admin = Admin(admin);
    let mut catalog = 0isize;
    loop {
        let mut previous = catalog;
        // SAFETY: an open context and the hash; `previous` is the last
        // catalog context (closed by the call) or 0
        catalog = unsafe { CryptCATAdminEnumCatalogFromHash(admin.0, hash, None, Some(&mut previous)) };
        if catalog == 0 {
            return Ok(false);
        }
        let mut info = CATALOG_INFO { cbStruct: size_of::<CATALOG_INFO>() as u32, ..Default::default() };
        // SAFETY: the catalog context just returned; the structure has its size
        let named = unsafe { CryptCATCatalogInfoFromContext(catalog, &mut info, 0) }.is_ok();
        if named && verify(&admin, &info, hash) {
            // SAFETY: the catalog context, not used after this
            unsafe {
                let _ = CryptCATAdminReleaseCatalogContext(admin.0, catalog, 0);
            }
            return Ok(true);
        }
    }
}

/// Whether the catalog's signature is valid and trusted, and covers `hash`
fn verify(admin: &Admin, catalog: &CATALOG_INFO, hash: &[u8]) -> bool {
    let tag: Vec<u16> = hash.iter().flat_map(|b| format!("{b:02X}").into_bytes()).map(u16::from).chain([0]).collect();
    let mut hash = hash.to_vec();
    let mut info = WINTRUST_CATALOG_INFO {
        cbStruct: size_of::<WINTRUST_CATALOG_INFO>() as u32,
        pcwszCatalogFilePath: PCWSTR(catalog.wszCatalogFile.as_ptr()),
        pcwszMemberTag: PCWSTR(tag.as_ptr()),
        // The hash is given: no file is read
        pcwszMemberFilePath: PCWSTR::null(),
        pbCalculatedFileHash: hash.as_mut_ptr(),
        cbCalculatedFileHash: hash.len() as u32,
        hCatAdmin: admin.0,
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_CATALOG,
        Anonymous: WINTRUST_DATA_0 { pCatalog: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data`, `info` and what they point to live for both calls; no
    // window (no UI). The second closes the state the first opened.
    unsafe {
        let result = WinVerifyTrust(HWND(-1isize as *mut _), &mut action, (&raw mut data).cast());
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(HWND(-1isize as *mut _), &mut action, (&raw mut data).cast());
        result == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Files of this PC's driver store: some programs, some others
    fn store_files() -> Vec<PathBuf> {
        let store = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\DriverStore\FileRepository");
        let mut packages: Vec<PathBuf> = std::fs::read_dir(store).unwrap().flatten().map(|e| e.path()).collect();
        packages.sort();
        let (mut programs, mut others) = (Vec::new(), Vec::new());
        for file in packages.iter().filter_map(|p| std::fs::read_dir(p).ok()).flatten().flatten().map(|e| e.path()) {
            let len = std::fs::metadata(&file).map_or(0, |m| if m.is_file() { m.len() } else { 0 });
            // Some files have one byte or none
            if !(1024..4 << 20).contains(&len) {
                continue;
            }
            match file.extension().and_then(|e| e.to_str()) {
                Some("sys" | "dll") => programs.push(file),
                Some("inf" | "bin" | "dat") => others.push(file),
                _ => {}
            }
        }
        let spread = |v: Vec<PathBuf>| {
            let step = (v.len() / 25).max(1);
            v.into_iter().step_by(step)
        };
        spread(programs).chain(spread(others)).collect()
    }

    /// The hash of the bytes in memory is the one Windows makes of the file
    #[test]
    fn the_hash_is_windows_own() {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Security::Cryptography::Catalog::CryptCATAdminCalcHashFromFileHandle2;
        let mut admin = 0isize;
        // SAFETY: as in in_catalog
        unsafe { CryptCATAdminAcquireContext2(&mut admin, Some(&DRIVER_CATALOGS), w!("SHA256"), None, None) }.unwrap();
        let admin = Admin(admin);
        let files = store_files();
        assert!(files.len() > 10);
        for f in files {
            let file = std::fs::File::open(&f).unwrap();
            let mut theirs = [0u8; 32];
            let mut len = 32u32;
            // SAFETY: an open file; the buffer holds `len` bytes
            unsafe {
                CryptCATAdminCalcHashFromFileHandle2(
                    admin.0,
                    HANDLE(file.as_raw_handle()),
                    &mut len,
                    Some(theirs.as_mut_ptr()),
                    None,
                )
            }
            .unwrap();
            let ours = hash(BCRYPT_SHA256_ALG_HANDLE, &covered(&std::fs::read(&f).unwrap())).unwrap();
            assert_eq!(ours, theirs, "{}", f.display());
        }
    }

    #[test]
    fn a_drivers_files_are_signed_and_changed_ones_are_not() {
        let dir = std::env::temp_dir().join(format!("bc-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = store_files();
        let mut signed = [0, 0];
        for (i, f) in files.iter().enumerate() {
            let data = std::fs::read(f).unwrap();
            let Some(read) = read_signed(f).unwrap() else { continue };
            let program = Pe::of(&data).is_some();
            signed[usize::from(program)] += 1;
            assert!(program || read == data);
            // Another place does not matter, one byte does
            let copy = dir.join(format!("{i}.bin"));
            std::fs::write(&copy, &data).unwrap();
            assert_eq!(read_signed(&copy).unwrap().as_ref(), Some(&read));
            let mut changed = data.clone();
            changed[data.len() / 3] ^= 1;
            std::fs::write(&copy, &changed).unwrap();
            assert_eq!(read_signed(&copy).unwrap(), None, "{}", f.display());
            // What no hash covers is not handed on
            if let Some(pe) = Pe::of(&data).filter(|pe| pe.after > pe.end + 16) {
                let mut changed = data.clone();
                changed[pe.after - 1] ^= 0xFF;
                changed[pe.checksum] ^= 0xFF;
                std::fs::write(&copy, &changed).unwrap();
                assert_eq!(read_signed(&copy).unwrap(), Some(read));
            }
        }
        println!("{} files: {} signed others, {} signed programs", files.len(), signed[0], signed[1]);
        assert!(signed[0] > 0 && signed[1] > 0, "{signed:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_in_no_catalog_is_not_signed() {
        let file = std::env::temp_dir().join(format!("bc-catalog-none-{}.bin", std::process::id()));
        std::fs::write(&file, b"Realtech, but made by someone else").unwrap();
        assert_eq!(read_signed(&file).unwrap(), None);
        std::fs::remove_file(&file).unwrap();
        assert!(read_signed(&file).is_err());
        // Listed by nobody: no catalog verifies for it either
        assert!(!in_catalog(w!("SHA256"), &[7; 32]).unwrap());
    }

    /// A trusted catalog does not vouch for a hash it does not hold
    #[test]
    fn a_catalog_vouches_only_for_its_own() {
        let signed = |f: &PathBuf| {
            let h = hash(BCRYPT_SHA256_ALG_HANDLE, &covered(&std::fs::read(f).unwrap())).unwrap();
            let mut admin = 0isize;
            // SAFETY: as in in_catalog
            unsafe { CryptCATAdminAcquireContext2(&mut admin, Some(&DRIVER_CATALOGS), w!("SHA256"), None, None) }
                .unwrap();
            let admin = Admin(admin);
            // SAFETY: as in in_catalog, the first catalog only
            let catalog = unsafe { CryptCATAdminEnumCatalogFromHash(admin.0, &h, None, None) };
            if catalog == 0 {
                return None;
            }
            let mut info = CATALOG_INFO { cbStruct: size_of::<CATALOG_INFO>() as u32, ..Default::default() };
            // SAFETY: as in in_catalog
            unsafe {
                CryptCATCatalogInfoFromContext(catalog, &mut info, 0).unwrap();
                let _ = CryptCATAdminReleaseCatalogContext(admin.0, catalog, 0);
            }
            Some((admin, info, h))
        };
        let (admin, info, h) = store_files().iter().find_map(signed).expect("a SHA-256 catalog");
        assert!(verify(&admin, &info, &h));
        let mut other = h.clone();
        other[0] ^= 1;
        assert!(!verify(&admin, &info, &other));
    }
}
