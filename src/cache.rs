use std::{
    fs,
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use dashmap::DashMap;
use directories::ProjectDirs;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use url::Url;

use crate::{args::Args, error::Result};

/// Options for loading cache
#[derive(Copy, Clone, Debug)]
pub(crate) enum CachePath<'a> {
    Default,
    #[allow(dead_code)]
    Path(&'a Path),
}

/// Describes a sitemap result that can be serialized to disk
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CacheValue {
    pub(crate) timestamp: Timestamp,
    pub(crate) retry_after: Option<SignedDuration>,
    pub(crate) last_modified: Option<String>,
    pub(crate) etag: Option<String>,
    pub(crate) body: Option<String>,
}

/// Get the path to cache location.
pub(crate) fn get_cache_path() -> Option<PathBuf> {
    if let Some(proj_dirs) = ProjectDirs::from("dev", "hsiao", "sitemap2urllist") {
        return Some(proj_dirs.cache_dir().join("cache.json"));
    }
    None
}

pub(crate) type Cache = DashMap<Url, CacheValue>;

pub(crate) trait StoreExt {
    /// Store the cache under the given path. Update access timestamps
    fn store<T: AsRef<Path>>(&self, path: T) -> Result<()>;

    /// Load cache from path. Discard entries older than `max_age_secs`
    fn load<T: AsRef<Path>>(path: T, max_age_secs: u64, now: Timestamp) -> Result<Cache>;
}

impl StoreExt for Cache {
    fn store<T: AsRef<Path>>(&self, path: T) -> Result<()> {
        // Ensure the parent directory exists
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Open without truncating: the file may only be emptied after the
        // exclusive lock is held, or concurrent readers holding the shared
        // lock would see their data vanish mid-read.
        let f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        f.lock()?;
        f.set_len(0)?;
        let mut w = BufWriter::new(f);
        serde_json::to_writer_pretty(&mut w, self)?;
        // BufWriter's Drop swallows write errors; flush so they surface.
        w.flush()?;
        Ok(())
    }

    fn load<T: AsRef<Path>>(path: T, max_age_secs: u64, now: Timestamp) -> Result<Cache> {
        let clamped_secs = i64::try_from(max_age_secs).unwrap_or(i64::MAX);
        let f = fs::File::open(path)?;
        // Acquire a shared lock so multiple readers can coexist, but no writers
        f.lock_shared()?;
        let r = BufReader::new(f);
        let map: DashMap<Url, CacheValue> = serde_json::from_reader(r)?;

        // Remove entries older than `max_age_secs`.
        let threshold = SignedDuration::from_secs(clamped_secs);
        map.retain(|_, v| (now - v.timestamp) < threshold);

        Ok(map)
    }
}

/// Persist the cache, best-effort.
///
/// The cache is purely an optimization, so a failed write (read-only cache
/// dir, full disk) only logs a warning; failing the run here would report an
/// error exit for a run whose fetches and output all succeeded.
pub(crate) fn store_cache(cache: &Cache, no_cache: bool, cache_path: CachePath) {
    if no_cache {
        return;
    }
    let path = match cache_path {
        CachePath::Default => {
            let Some(path) = get_cache_path() else { return };
            path
        }
        CachePath::Path(p) => p.to_path_buf(),
    };
    if let Err(e) = cache.store(path) {
        warn!("Error while storing cache: {e}. Continuing without.");
    }
}

/// Load cache (if exists and is still valid).
///
/// This returns an `Option` as starting without a cache is a common scenario
/// and we silently discard errors on purpose.
pub(crate) fn load_cache(args: &Args, cache_path: CachePath) -> Option<Cache> {
    if args.no_cache {
        return None;
    }
    let default_cache_path = get_cache_path();
    let cache_path = match cache_path {
        CachePath::Default if default_cache_path.is_none() => return None,
        CachePath::Default => default_cache_path.unwrap(),
        CachePath::Path(p) => p.to_path_buf(),
    };
    // Discard entire cache if it hasn't been updated since `max_cache_age`.
    // This is an optimization, which avoids iterating over the file and
    // checking the age of each entry.
    match fs::metadata(&cache_path) {
        Err(_e) => {
            // No cache found; silently start with empty cache
            return None;
        }
        Ok(metadata) => {
            let modified = metadata.modified().ok()?;
            let elapsed = modified.elapsed().ok()?;
            if elapsed > args.max_cache_age {
                warn!(
                    "Cache is too old (age: {:#?}, max age: {:#?}). Discarding and recreating.",
                    Duration::from_secs(elapsed.as_secs()),
                    Duration::from_secs(args.max_cache_age.as_secs())
                );
                return None;
            }
            info!(
                "Cache is recent (age: {:#?}, max age: {:#?}). Using.",
                Duration::from_secs(elapsed.as_secs()),
                Duration::from_secs(args.max_cache_age.as_secs())
            );
        }
    }

    let cache = Cache::load(cache_path, args.max_cache_age.as_secs(), Timestamp::now());
    match cache {
        Ok(cache) => Some(cache),
        Err(e) => {
            warn!("Error while loading cache: {e}. Continuing without.");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::{fs::File, thread::sleep, time::Duration as StdDuration};

    use jiff::{SignedDuration, Timestamp};
    use tempfile::NamedTempFile;
    use tempfile::TempDir;
    use url::Url;

    use hegel::TestCase;
    use hegel::generators::{self, Generator};

    use crate::jiff_generators;

    use super::*;

    fn bounded_timestamp(secs: i64) -> Timestamp {
        let secs = secs.clamp(Timestamp::MIN.as_second(), Timestamp::MAX.as_second());
        Timestamp::from_second(secs).expect("failed to clamp timestamp")
    }

    // Cap on generated collection sizes. The cache is a flat map, so its
    // round-trip and age-filtering properties are fully exercised well below this;
    // a larger cap mostly inflates per-case entropy and runtime.
    const MAX_TEST_ENTRIES: usize = 50;

    // A well-formed http(s) URL, enough to act as a distinct cache key. Printing
    // it as a `Url::parse` call keeps a reported counterexample pasteable back
    // into a test, which the derived `Debug` (a dump of the parser's internal
    // offsets) would not be.
    fn urls() -> impl hegel::PrintableGenerator<Url> {
        generators::from_regex(r"https?://[a-z]{1,10}\.[a-z]{2,5}/[a-z]{0,15}")
            .fullmatch(true)
            .map(|s| Url::parse(&s).expect("generated string is a valid URL"))
            .print_with(|url, printer| {
                printer.text(&format!("Url::parse({:?}).unwrap()", url.as_str()));
            })
    }

    // A `CacheValue` with arbitrary fields.
    #[hegel::composite]
    fn cache_values(tc: &hegel::TestCase) -> CacheValue {
        // The string fields are opaque cache payloads; capping their length keeps
        // per-case entropy modest when many values populate a collection, while
        // still exercising escaping and unicode.
        let text = || generators::optional(generators::text().max_size(64));
        CacheValue {
            timestamp: tc.draw(jiff_generators::timestamps()),
            retry_after: tc.draw(generators::optional(jiff_generators::signed_durations())),
            last_modified: tc.draw(text()),
            etag: tc.draw(text()),
            body: tc.draw(text()),
        }
    }

    // A value with all-None optional fields survives a store/load round-trip.
    #[hegel::test]
    fn round_trip_all_none_fields(tc: hegel::TestCase) {
        let url = tc.draw(urls());
        let cache: Cache = DashMap::new();
        let cv = CacheValue {
            timestamp: Timestamp::now(),
            retry_after: None,
            last_modified: None,
            etag: None,
            body: None,
        };
        cache.insert(url.clone(), cv.clone());

        let tmp = NamedTempFile::new().expect("temp file");
        cache.store(tmp.path()).expect("store succeeds");

        let loaded = Cache::load(tmp.path(), u64::MAX, Timestamp::now()).expect("load succeeds");
        let loaded_val = loaded.get(&url).expect("key present after load");
        assert_eq!(&*loaded_val, &cv);
    }

    // An enormous max_age is clamped rather than overflowing, so the entry loads.
    #[hegel::test]
    fn load_clamps_max_age(tc: hegel::TestCase) {
        let url = tc.draw(urls());
        let value = tc.draw(cache_values());
        let cache: Cache = DashMap::new();
        cache.insert(url.clone(), value);
        let tmp = NamedTempFile::new().expect("temp file");
        cache.store(tmp.path()).expect("store succeeds");

        let loaded_large =
            Cache::load(tmp.path(), u64::MAX, Timestamp::now()).expect("load succeeds");
        let loaded_clamped = Cache::load(tmp.path(), i64::MAX.cast_unsigned(), Timestamp::now())
            .expect("load succeeds");

        assert!(loaded_large.contains_key(&url));
        assert!(loaded_clamped.contains_key(&url));
    }

    // Every entry round-trips identically through store/load. Iterating the cache
    // (rather than the raw inputs) sidesteps any duplicate-key collisions. Fewer
    // cases than the default since each one writes and reads a whole cache file.
    #[hegel::test(test_cases = 25)]
    fn round_trip_preserves_entries(tc: hegel::TestCase) {
        let n = tc.draw(
            generators::integers::<usize>()
                .min_value(0)
                .max_value(MAX_TEST_ENTRIES),
        );
        let cache: Cache = DashMap::new();
        for _ in 0..n {
            cache.insert(tc.draw(urls()), tc.draw(cache_values()));
        }

        let tmp = NamedTempFile::new().expect("temp file");
        cache.store(tmp.path()).expect("store succeeds");

        let loaded = Cache::load(tmp.path(), u64::MAX, Timestamp::now()).expect("load succeeds");
        for entry in &cache {
            let loaded_val = loaded.get(entry.key()).expect("key present after load");
            assert_eq!(&*loaded_val, entry.value());
        }
        assert_eq!(loaded.len(), cache.len());
    }

    // Loading discards exactly the entries older than max_age. Fewer cases than
    // the default since each one writes and reads a whole cache file.
    #[hegel::test(test_cases = 25)]
    fn age_filter_discards_old_entries(tc: hegel::TestCase) {
        let now_secs = tc.draw(
            generators::integers::<i64>()
                .min_value(10_000)
                .max_value(Timestamp::MAX.as_second()),
        );
        let max_age = tc.draw(generators::integers::<u32>().min_value(0).max_value(10_000));
        let n = tc.draw(
            generators::integers::<usize>()
                .min_value(0)
                .max_value(MAX_TEST_ENTRIES),
        );

        let now = bounded_timestamp(now_secs);
        let max_age_duration = SignedDuration::from_secs(i64::from(max_age));

        let cache: Cache = DashMap::new();
        for i in 0..n {
            let url = tc.draw(urls());
            let mut value = tc.draw(cache_values());
            // Make every even-indexed entry older than max_age.
            if i % 2 == 0 {
                value.timestamp = now - max_age_duration - SignedDuration::from_secs(1);
            } else {
                value.timestamp = now;
            }
            cache.insert(url, value);
        }

        let tmp = NamedTempFile::new().expect("temp file");
        cache.store(tmp.path()).expect("store succeeds");
        let loaded = Cache::load(tmp.path(), max_age.into(), now).expect("load succeeds");

        for entry in &cache {
            let cutoff = now - max_age_duration;
            let should_keep = entry.value().timestamp > cutoff;
            assert_eq!(loaded.contains_key(entry.key()), should_keep);
        }
    }

    // Stateful model test: the cache (subject) must agree with a HashMap (model)
    // after every insert, get, and store/reload. This is the highest-value check
    // for a keyed data structure with persistence, exercising overwrite and
    // round-trip paths the isolated property tests above cannot.
    struct CacheModel {
        subject: Cache,
        model: HashMap<Url, CacheValue>,
        urls: Vec<Url>,
    }

    // Rule and invariant methods must take `TestCase` by value to match the
    // fn-pointer type hegel's `Rule::new` expects, but `tc.draw()` only borrows it.
    #[hegel::state_machine]
    #[expect(clippy::needless_pass_by_value)]
    impl CacheModel {
        #[rule]
        fn insert(&mut self, tc: TestCase) {
            let i = tc.draw(
                generators::integers::<usize>()
                    .min_value(0)
                    .max_value(self.urls.len() - 1),
            );
            let url = self.urls[i].clone();
            let value = tc.draw(cache_values());
            self.subject.insert(url.clone(), value.clone());
            self.model.insert(url, value);
        }

        #[rule]
        fn get(&mut self, tc: TestCase) {
            let i = tc.draw(
                generators::integers::<usize>()
                    .min_value(0)
                    .max_value(self.urls.len() - 1),
            );
            let url = &self.urls[i];
            let from_subject = self.subject.get(url).map(|e| e.value().clone());
            let from_model = self.model.get(url).cloned();
            assert_eq!(from_subject, from_model);
        }

        #[rule]
        fn store_reload(&mut self, _tc: TestCase) {
            let tmp = NamedTempFile::new().expect("temp file");
            self.subject.store(tmp.path()).expect("store succeeds");
            // u64::MAX keeps every entry, so a reload should be a pure round-trip.
            let reloaded =
                Cache::load(tmp.path(), u64::MAX, Timestamp::now()).expect("load succeeds");
            self.subject = reloaded;
        }

        #[invariant]
        fn agrees_with_model(&self, _tc: TestCase) {
            assert_eq!(self.subject.len(), self.model.len());
            for (url, value) in &self.model {
                let got = self.subject.get(url).expect("model key present in subject");
                assert_eq!(&*got, value);
            }
        }
    }

    #[hegel::test]
    fn cache_matches_hashmap_model(tc: hegel::TestCase) {
        let urls = vec![
            Url::parse("https://a.example/").unwrap(),
            Url::parse("https://b.example/").unwrap(),
            Url::parse("https://c.example/sitemap").unwrap(),
            Url::parse("https://d.example/sitemap.xml").unwrap(),
        ];
        let machine = CacheModel {
            subject: DashMap::new(),
            model: HashMap::new(),
            urls,
        };
        hegel::stateful::machine(machine).run(tc);
    }

    #[test]
    fn store_waits_for_readers_instead_of_truncating_under_them() {
        let url = Url::parse("https://example.test/").unwrap();
        let value = CacheValue {
            timestamp: Timestamp::now(),
            retry_after: None,
            last_modified: None,
            etag: None,
            body: Some("body".to_string()),
        };
        let cache = Cache::new();
        cache.insert(url.clone(), value);

        let tmp = NamedTempFile::new().expect("temp file");
        cache.store(tmp.path()).expect("initial store");

        // A concurrent reader mid-read: holds the shared lock.
        let reader = File::open(tmp.path()).expect("open for read");
        reader.lock_shared().expect("shared lock");

        // A second store must block on the lock without having touched the
        // file; truncating first would yank the data out from under readers.
        let path = tmp.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            let cache = Cache::new();
            cache.insert(
                Url::parse("https://other.test/").unwrap(),
                CacheValue {
                    timestamp: Timestamp::now(),
                    retry_after: None,
                    last_modified: None,
                    etag: None,
                    body: None,
                },
            );
            cache.store(&path).expect("store after readers release");
        });

        // Give the writer ample time to reach its truncation.
        sleep(StdDuration::from_millis(200));
        let len = fs::metadata(tmp.path()).expect("metadata").len();
        assert!(
            len > 0,
            "store truncated the file while a reader held the lock"
        );

        drop(reader);
        writer.join().expect("writer thread");

        // After the lock was released the new contents landed intact.
        let loaded = Cache::load(tmp.path(), u64::MAX, Timestamp::now()).expect("load succeeds");
        assert!(loaded.contains_key(&Url::parse("https://other.test/").unwrap()));
        assert!(!loaded.contains_key(&url));
    }

    #[test]
    fn store_cache_swallows_write_failures() {
        let cache = Cache::new();
        cache.insert(
            Url::parse("https://example.test/").unwrap(),
            CacheValue {
                timestamp: Timestamp::now(),
                retry_after: None,
                last_modified: None,
                etag: None,
                body: None,
            },
        );
        // The parent "directory" is a file, so every write attempt fails. The
        // cache is an optimization: failure must not propagate to the run.
        let blocker = NamedTempFile::new().expect("temp file");
        let path = blocker.path().join("sub").join("cache.json");
        super::store_cache(&cache, false, CachePath::Path(&path));
        assert!(!path.exists());
    }

    #[test]
    fn store_cache_respects_no_cache_and_writes_otherwise() {
        let cache = Cache::new();
        let url = Url::parse("https://example.test/").unwrap();
        let value = CacheValue {
            timestamp: Timestamp::now(),
            retry_after: None,
            last_modified: None,
            etag: None,
            body: Some("body".to_string()),
        };
        cache.insert(url.clone(), value.clone());

        let tmpdir = TempDir::new().expect("tempdir");
        let path = tmpdir.path().join("cache.json");

        super::store_cache(&cache, true, CachePath::Path(&path));
        assert!(!path.exists(), "no_cache must not write anything");

        super::store_cache(&cache, false, CachePath::Path(&path));
        let loaded = Cache::load(&path, u64::MAX, Timestamp::now()).expect("load succeeds");
        assert_eq!(&*loaded.get(&url).expect("key present"), &value);
    }

    #[test]
    fn load_cache_returns_none_when_cache_disabled() {
        let tmp_cache_path = NamedTempFile::new().expect("temp file");
        let args = Args {
            no_cache: true,
            ..Default::default()
        };
        assert!(super::load_cache(&args, CachePath::Path(tmp_cache_path.path())).is_none());
    }

    #[test]
    fn load_cache_returns_none_when_no_file() {
        let tmpdir = TempDir::new().expect("tempdir");
        let tmp_cache_path = tmpdir.path().join("nonexistent");
        let args = Args {
            no_cache: false,
            ..Default::default()
        };
        // Ensure no cache file exists
        let _ = fs::remove_file(&tmp_cache_path);
        assert!(super::load_cache(&args, CachePath::Path(tmp_cache_path.as_path())).is_none());
    }

    #[test]
    fn load_cache_discards_too_old_file_and_returns_none() {
        let tmp_cache_path = NamedTempFile::new().expect("temp file");
        File::create(&tmp_cache_path).expect("create cache file");

        // Ensure the file's mtime is at least in the past relative to the check
        sleep(StdDuration::from_millis(10));

        // Use a max_cache_age smaller than the sleep to make the file "too old"
        let args = Args {
            no_cache: false,
            max_cache_age: Duration::from_millis(1),
            ..Default::default()
        };

        // Should detect file too old and return None
        assert!(super::load_cache(&args, CachePath::Path(tmp_cache_path.path())).is_none());
    }

    #[test]
    fn load_cache_uses_recent_file_and_loads_entries() {
        let tmp_cache_path = NamedTempFile::new().expect("temp file");

        // Prepare a real cache JSON under the expected filename
        let url = Url::parse("https://example.test/").unwrap();
        let value = CacheValue {
            timestamp: Timestamp::now(),
            retry_after: None,
            last_modified: Some("Mon, 01 Jan 2000 00:00:00 GMT".into()),
            etag: Some("etag".into()),
            body: Some("body".into()),
        };
        let cache = Cache::new();
        cache.insert(url.clone(), value.clone());
        cache.store(&tmp_cache_path).expect("store");

        let args = Args {
            no_cache: false,
            max_cache_age: Duration::from_hours(24),
            ..Default::default()
        };

        // Should return Some(Cache) and contain our entry
        let loaded =
            super::load_cache(&args, CachePath::Path(tmp_cache_path.path())).expect("some cache");
        assert!(loaded.contains_key(&url));
        let loaded_val = loaded.get(&url).expect("get");
        assert_eq!(&*loaded_val, &value);
    }

    #[test]
    fn cache_round_trip_prunes_entries_that_are_old() {
        let tmp_cache_path = NamedTempFile::new().expect("temp file");

        // Prepare a real cache JSON under the expected filename
        let cache = Cache::new();
        let valid_url = Url::parse("https://example.test/").unwrap();
        let valid_value = CacheValue {
            timestamp: Timestamp::now(),
            retry_after: None,
            last_modified: Some("Mon, 01 Jan 2000 00:00:00 GMT".into()),
            etag: Some("etag".into()),
            body: Some("body".into()),
        };
        cache.insert(valid_url.clone(), valid_value.clone());

        // Too old, should be filtered
        let expired_url = Url::parse("https://example2.test/").unwrap();
        let expired_value = CacheValue {
            timestamp: Timestamp::now() - Duration::from_hours(48),
            retry_after: None,
            last_modified: Some("Mon, 01 Jan 2000 00:00:00 GMT".into()),
            etag: Some("etag".into()),
            body: Some("body".into()),
        };
        cache.insert(expired_url.clone(), expired_value.clone());
        cache.store(&tmp_cache_path).expect("store");

        let args = Args {
            no_cache: false,
            max_cache_age: Duration::from_hours(24),
            ..Default::default()
        };

        // Should return Some(Cache) and contain only the valid entry
        let loaded =
            super::load_cache(&args, CachePath::Path(tmp_cache_path.path())).expect("some cache");
        assert!(loaded.contains_key(&valid_url));
        assert!(!loaded.contains_key(&expired_url));
        let loaded_val = loaded.get(&valid_url).expect("get");
        assert_eq!(&*loaded_val, &valid_value);

        // After loading with the config, storing again should prune old entries
        loaded.store(&tmp_cache_path).expect("store");
        let loaded =
            super::load_cache(&args, CachePath::Path(tmp_cache_path.path())).expect("some cache");
        assert!(loaded.contains_key(&valid_url));
        assert!(!loaded.contains_key(&expired_url));
    }
}
