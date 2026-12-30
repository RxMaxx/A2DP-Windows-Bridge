//! Two threads, or two processes, that change one file. Nobody may read a
//! file as it was before for long: the next change is made from what was read
//! and would put the older keys back.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bt_api::store::LinkKeyStore;
use bt_store::link_keys::{self, FileLinkKeyStore};
use bt_store::saver::Saver;
use bt_store::secret_files::{self, SecretFiles};

const ADAPTER: [u8; 6] = [0xA1; 6];
const FIRST: [u8; 6] = [1; 6];
const SECOND: [u8; 6] = [2; 6];

/// As the platform layers do it: every writer of a file has the same
/// temporary one
fn to_disk(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::thread::sleep(Duration::from_micros(300));
    std::fs::rename(&tmp, path)
}

/// How long every read of the disk takes, in milliseconds
static SLOW_READS: AtomicU64 = AtomicU64::new(0);
/// How long the next read of an unencrypted file takes to encrypt it
static SLOW_ENCRYPTION: AtomicU64 = AtomicU64::new(0);

/// "Encrypted" files begin with the comment. As the platform layers do it,
/// another one is encrypted as it is read.
fn from_disk(path: &Path) -> io::Result<Vec<u8>> {
    let data = std::fs::read(path)?;
    std::thread::sleep(Duration::from_millis(SLOW_READS.load(Ordering::Relaxed)));
    if !data.is_empty() && !data.starts_with(b"#") {
        std::thread::sleep(Duration::from_millis(SLOW_ENCRYPTION.swap(0, Ordering::Relaxed)));
        to_disk(path, &[b"# encrypted\n", data.as_slice()].concat())?;
    }
    Ok(data)
}

/// One test at a time: they differ in whether there is a saver
fn turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    secret_files::set(SecretFiles { read: from_disk, write: to_disk });
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = std::env::temp_dir().join(format!("bluecaster-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

    fn keys(&self) -> PathBuf {
        self.0.join("link_keys.txt")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Keys = Vec<([u8; 6], u8)>;

fn read(file: &Path) -> Keys {
    FileLinkKeyStore::open(file).entries().iter().map(|e| (e.addr, e.key[0])).collect()
}

/// Read without the crate
fn on_disk(file: &Path) -> Keys {
    let text = std::fs::read_to_string(file).unwrap();
    let of = |l: &str| {
        let mut words = l.split_whitespace();
        Some((bt_api::parse_addr(words.next()?)?, u8::from_str_radix(words.next()?.get(..2)?, 16).ok()?))
    };
    text.lines().filter(|l| !l.starts_with('#')).filter_map(of).collect()
}

/// Another process gives the device another key. The file keeps its size and
/// the time of its last write, as clocks do not tell two quick writes apart.
fn rewrite(file: &Path, old: u8, new: u8) {
    let time = std::fs::metadata(file).unwrap().modified().unwrap();
    let key = |k: u8| format!("{k:02x}").repeat(16);
    let text = std::fs::read_to_string(file).unwrap().replace(&key(old), &key(new));
    std::fs::write(file, text).unwrap();
    std::fs::File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
}

fn a_rewrite_with_the_same_size_and_time_is_read(folder: &Folder, within: Duration) {
    let file = folder.keys();
    link_keys::store(&file, &FIRST, &[1; 16], 4);
    assert_eq!(read(&file), [(FIRST, 1)]);
    rewrite(&file, 1, 2);
    let rewritten = Instant::now();
    while read(&file) != [(FIRST, 2)] {
        assert!(rewritten.elapsed() < within, "still the older key");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The other process's key is not lost with the next change
    link_keys::store(&file, &SECOND, &[3; 16], 4);
    assert_eq!(on_disk(&file), [(FIRST, 2), (SECOND, 3)]);
}

#[test]
fn a_rewrite_shows_without_a_saver() {
    let _turn = turn();
    a_rewrite_with_the_same_size_and_time_is_read(&Folder::new("rewrite-alone"), Duration::ZERO);
}

/// Not at once: a file that was just written is read again after 5 s
#[test]
fn a_rewrite_shows_with_a_saver_a_little_later() {
    let _turn = turn();
    let _saver = Saver::start().unwrap();
    a_rewrite_with_the_same_size_and_time_is_read(&Folder::new("rewrite-saver"), Duration::from_secs(20));
}

/// Every read is one of the disk, however old the file is
fn nothing_is_kept_in_memory(folder: &Folder) {
    let file = folder.keys();
    link_keys::store(&file, &FIRST, &[1; 16], 4);
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options().write(true).open(&file).unwrap().set_modified(old).unwrap();
    assert_eq!(read(&file), [(FIRST, 1)]);
    rewrite(&file, 1, 2);
    assert_eq!(read(&file), [(FIRST, 2)]);
}

#[test]
fn nothing_is_kept_in_memory_without_a_saver() {
    let _turn = turn();
    nothing_is_kept_in_memory(&Folder::new("nothing-kept"));
}

/// Somebody may still read the files then
#[test]
fn nothing_is_kept_in_memory_once_the_stack_stopped() {
    let _turn = turn();
    let saver = Saver::start().unwrap();
    saver.finish();
    nothing_is_kept_in_memory(&Folder::new("nothing-kept-after"));
}

/// As the core does when the stack did not answer in time and still runs
#[test]
fn two_threads_without_a_saver_lose_no_key() {
    let _turn = turn();
    let folder = Folder::new("two-threads");
    let file = folder.keys();
    for round in 0..200u8 {
        std::thread::scope(|s| {
            for device in [FIRST, SECOND] {
                let file = &file;
                s.spawn(move || link_keys::store(file, &device, &[round; 16], 4));
            }
        });
        let mut keys = read(&file);
        assert_eq!(keys, on_disk(&file), "round {round}");
        keys.sort();
        assert_eq!(keys, [(FIRST, round), (SECOND, round)], "round {round}");
    }
}

/// A device is forgotten while the stack stores the key of another one
#[test]
fn forgetting_a_device_loses_no_new_key_of_another() {
    let _turn = turn();
    let folder = Folder::new("forget-and-pair");
    let shared = folder.keys();
    let saver = Arc::new(Saver::start().unwrap());
    let mut own = FileLinkKeyStore::open_for_adapter(&shared, &ADAPTER).saved_by(Some(saver.clone()));
    let held = link_keys::adapter_file(&shared, &ADAPTER);
    for round in 0..200u8 {
        own.put(&SECOND, &[round; 16], 4);
        own.delete(&SECOND);
        link_keys::store(&shared, &SECOND, &[round; 16], 4);
        std::thread::scope(|s| {
            s.spawn(|| link_keys::forget_except(&shared, Some(&held), &SECOND));
            s.spawn(|| own.put(&FIRST, &[round; 16], 4));
        });
        saver.wait();
        assert_eq!((read(&shared), on_disk(&shared)), (vec![(FIRST, round)], vec![(FIRST, round)]), "round {round}");
        assert_eq!(on_disk(&held), [(FIRST, round)], "round {round}");
    }
}

fn time_of(call: impl FnOnce()) -> Duration {
    let began = Instant::now();
    call();
    began.elapsed()
}

/// The time of a read, in milliseconds
const SLOW: u64 = 300;
/// Without any read of the disk
const AT_ONCE: Duration = Duration::from_millis(SLOW / 2);

/// The stack's thread stores keys while audio plays
#[test]
fn a_key_right_after_another_waits_for_no_read() {
    let _turn = turn();
    let folder = Folder::new("key-after-key");
    let shared = folder.keys();
    let saver = Arc::new(Saver::start().unwrap());
    let mut own = FileLinkKeyStore::open_for_adapter(&shared, &ADAPTER).saved_by(Some(saver.clone()));
    own.keep_replaced(&FIRST, &[9; 16], 4);
    own.put(&FIRST, &[1; 16], 4);
    own.refuse_from_le(&FIRST);
    saver.wait();
    SLOW_READS.store(SLOW, Ordering::Relaxed);
    let took = time_of(|| {
        own.put(&SECOND, &[2; 16], 4);
        own.keep_replaced(&SECOND, &[8; 16], 4);
        own.delete(&FIRST);
    });
    SLOW_READS.store(0, Ordering::Relaxed);
    assert!(took < AT_ONCE, "{took:?}");
    saver.wait();
    assert_eq!(on_disk(&shared), [(SECOND, 2)]);
}

#[test]
fn a_key_stored_while_a_device_is_forgotten_waits_for_no_read() {
    let _turn = turn();
    let folder = Folder::new("key-while-forgetting");
    let shared = folder.keys();
    // Another adapter's file, not in memory
    link_keys::store_for_adapter(&shared, Some(&[0xB2; 6]), &SECOND, &[2; 16], 4);
    let saver = Arc::new(Saver::start().unwrap());
    let mut own = FileLinkKeyStore::open_for_adapter(&shared, &ADAPTER).saved_by(Some(saver.clone()));
    let held = link_keys::adapter_file(&shared, &ADAPTER);
    own.delete(&SECOND);
    own.put(&FIRST, &[1; 16], 4);
    saver.wait();
    SLOW_READS.store(SLOW, Ordering::Relaxed);
    let mut longest = Duration::ZERO;
    std::thread::scope(|s| {
        let forgets = s.spawn(|| link_keys::forget_except(&shared, Some(&held), &SECOND));
        let mut key = 1;
        while !forgets.is_finished() {
            key += 1;
            longest = longest.max(time_of(|| own.put(&FIRST, &[key; 16], 4)));
            std::thread::sleep(Duration::from_millis(5));
        }
        own.put(&FIRST, &[0; 16], 4);
    });
    SLOW_READS.store(0, Ordering::Relaxed);
    assert!(longest < AT_ONCE, "{longest:?}");
    saver.wait();
    assert_eq!((on_disk(&shared), on_disk(&held)), (vec![(FIRST, 0)], vec![(FIRST, 0)]));
    assert!(on_disk(&link_keys::adapter_file(&shared, &[0xB2; 6])).is_empty());
}

/// The first start with the file of an old version: it is encrypted as it is
/// read, and not over a key that was stored meanwhile
#[test]
fn encrypting_an_old_file_loses_no_new_key() {
    let _turn = turn();
    for with_a_saver in [false, true] {
        let folder = Folder::new("old-file");
        let file = folder.keys();
        std::fs::write(&file, format!("01-01-01-01-01-01 {} 4\n", "01".repeat(16))).unwrap();
        let _saver = with_a_saver.then(|| Saver::start().unwrap());
        SLOW_ENCRYPTION.store(200, Ordering::Relaxed);
        std::thread::scope(|s| {
            s.spawn(|| read(&file));
            while SLOW_ENCRYPTION.load(Ordering::Relaxed) != 0 {
                std::thread::yield_now();
            }
            link_keys::store(&file, &SECOND, &[2; 16], 4);
        });
        assert_eq!((read(&file), on_disk(&file)), (vec![(FIRST, 1), (SECOND, 2)], vec![(FIRST, 1), (SECOND, 2)]));
    }
}
