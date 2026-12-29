//! R7 & R11 Disk + Memory Cache and Hardened HTTPS Transport Layer.
//!
//! - **R7 (`RaidbotsWagoCache`)**: Caches Raidbots static JSON catalogs (`talents.json`,
//!   `equippable-items-full.json`, `enchantments.json`, `bonuses.json`) and
//!   `wago.tools/api/builds` with ETag (`If-None-Match` / `304 Not Modified`) revalidation,
//!   TTL freshness, atomic disk writes, and graceful offline fallback.
//! - **R11 (`BloodmalletCache`)**: Caches `bloodmallet.com/chart/get/{chart}/{fightStyle}/{wowClass}/{wowSpec}`
//!   with mandatory `>= 12h` (`>= 43,200s`) TTL enforcement, mandatory HTTP 200
//!   `status == "error"` rejection (never caching error payloads or clobbering valid cache),
//!   and graceful offline fallback.
#![allow(dead_code)]

use crate::atomic_fs::write_atomic_bytes;
use crate::engine_mgr::MAX_RAIDBOTS_STATIC_BYTES;
use crate::net_http::{
    ConditionalFetchResult, FetchError, FetchOptions, UrlPolicy, WAGO_BUILDS_URL,
    build_default_http_agent, fetch_to_writer_conditional,
};
use engine::bloodmallet::{
    BloodmalletCachePolicy, BloodmalletChart, BloodmalletChartKey, BloodmalletError,
    parse_bloodmallet_chart,
};
use engine::raidbots_cdn::{
    BonusesCatalog, CdnParseError, EnchantmentsCatalog, EquippableItemsFullCatalog,
    RAIDBOTS_CDN_DEFAULT_TTL_SECS, RaidbotsStaticCatalogKind, TalentsCatalog,
    WAGO_BUILDS_DEFAULT_TTL_SECS, WagoBuildsCatalog,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 4 MiB cap for Wago builds manifest (~568 KB live) and Bloodmallet chart JSONs (~66 KB live).
pub const MAX_METADATA_JSON_BYTES: u64 = 4 * 1024 * 1024;

/// Returns current UNIX timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Indicates how a cached value was satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheSource {
    MemoryHit,
    DiskHit,
    Revalidated304,
    NetworkFresh,
    OfflineFallback,
}

/// Value returned by `RaidbotsWagoCache` or `BloodmalletCache`.
#[derive(Clone, Debug)]
pub struct CachedValue<T> {
    pub value: T,
    pub source: CacheSource,
    pub fetched_at_unix_secs: u64,
    pub etag: Option<String>,
}

/// Conditional HTTP GET response returned by [`HttpCacheTransport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpCacheResponse {
    NotModified { etag: Option<String> },
    Ok { body: Vec<u8>, etag: Option<String> },
}

/// Transport abstraction allowing offline mocked unit tests with zero live network calls.
pub trait HttpCacheTransport {
    fn get_conditional(
        &self,
        url: &str,
        policy: UrlPolicy<'_>,
        max_bytes: u64,
        if_none_match: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<HttpCacheResponse, FetchError>;
}

/// Production hardened HTTPS transport backed by `crate::net_http` (`ureq` + `rustls` + gzip).
pub struct UreqCacheTransport {
    agent: ureq::Agent,
    timeout: Duration,
}

impl Default for UreqCacheTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqCacheTransport {
    pub fn new() -> Self {
        Self {
            agent: build_default_http_agent(),
            timeout: Duration::from_secs(120),
        }
    }
}

impl HttpCacheTransport for UreqCacheTransport {
    fn get_conditional(
        &self,
        url: &str,
        policy: UrlPolicy<'_>,
        max_bytes: u64,
        if_none_match: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<HttpCacheResponse, FetchError> {
        let mut body = Vec::new();
        let opts = FetchOptions {
            max_bytes,
            overall_timeout: self.timeout,
            accept_for_host: None,
        };
        match fetch_to_writer_conditional(
            &self.agent,
            url,
            policy,
            opts,
            if_none_match,
            cancel,
            &mut body,
            |_, _| {},
        )? {
            ConditionalFetchResult::NotModified { etag } => {
                Ok(HttpCacheResponse::NotModified { etag })
            }
            ConditionalFetchResult::Modified { etag, .. } => {
                Ok(HttpCacheResponse::Ok { body, etag })
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CdnSidecarMeta {
    etag: Option<String>,
    fetched_at_unix_secs: u64,
    ttl_secs: u64,
    sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BloodmalletSidecarMeta {
    key: BloodmalletChartKey,
    simc_hash: String,
    etag: Option<String>,
    fetched_at_unix_secs: u64,
    ttl_secs: u64,
    sha256: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn meta_path_for(payload_path: &Path) -> PathBuf {
    let mut os = payload_path.as_os_str().to_os_string();
    os.push(".meta.json");
    PathBuf::from(os)
}

fn is_ttl_fresh(fetched_at: u64, ttl_secs: u64, now_unix_secs: u64) -> bool {
    now_unix_secs >= fetched_at && now_unix_secs - fetched_at < ttl_secs
}

// ---------------------------------------------------------------------------
// R7 — Raidbots Static JSON Catalogs & Wago Build Discovery Cache
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum CdnCacheError {
    Fetch(FetchError),
    Parse(CdnParseError),
    Io(String),
}

impl fmt::Display for CdnCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CdnCacheError::Fetch(e) => write!(f, "CDN fetch failed: {e}"),
            CdnCacheError::Parse(e) => write!(f, "CDN parse failed: {e}"),
            CdnCacheError::Io(e) => write!(f, "CDN cache I/O failed: {e}"),
        }
    }
}

impl std::error::Error for CdnCacheError {}

#[derive(Clone)]
struct MemEntry<T> {
    value: Arc<T>,
    fetched_at_unix_secs: u64,
    etag: Option<String>,
}

/// Disk + memory cache for R7 Raidbots static JSON catalogs and Wago build discovery.
pub struct RaidbotsWagoCache {
    root: PathBuf,
    raidbots_ttl_secs: u64,
    wago_ttl_secs: u64,
    talents: Option<MemEntry<TalentsCatalog>>,
    equippable_full: Option<MemEntry<EquippableItemsFullCatalog>>,
    enchantments: Option<MemEntry<EnchantmentsCatalog>>,
    bonuses: Option<MemEntry<BonusesCatalog>>,
    wago_builds: Option<MemEntry<WagoBuildsCatalog>>,
}

impl RaidbotsWagoCache {
    pub fn new(cache_root: PathBuf) -> Self {
        Self {
            root: cache_root,
            raidbots_ttl_secs: RAIDBOTS_CDN_DEFAULT_TTL_SECS,
            wago_ttl_secs: WAGO_BUILDS_DEFAULT_TTL_SECS,
            talents: None,
            equippable_full: None,
            enchantments: None,
            bonuses: None,
            wago_builds: None,
        }
    }

    pub fn with_ttls(cache_root: PathBuf, raidbots_ttl_secs: u64, wago_ttl_secs: u64) -> Self {
        Self {
            root: cache_root,
            raidbots_ttl_secs,
            wago_ttl_secs,
            talents: None,
            equippable_full: None,
            enchantments: None,
            bonuses: None,
            wago_builds: None,
        }
    }

    pub fn raidbots_file_path(&self, kind: RaidbotsStaticCatalogKind) -> PathBuf {
        self.root.join("raidbots").join(kind.cache_filename())
    }

    pub fn wago_builds_file_path(&self) -> PathBuf {
        self.root.join("wago").join("builds.json")
    }

    pub fn fetch_talents<T: HttpCacheTransport>(
        &mut self,
        transport: &T,
        now_unix_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<CachedValue<Arc<TalentsCatalog>>, CdnCacheError> {
        let path = self.raidbots_file_path(RaidbotsStaticCatalogKind::Talents);
        let ttl = self.raidbots_ttl_secs;
        fetch_cdn_entry(
            &mut self.talents,
            &path,
            RaidbotsStaticCatalogKind::Talents.url(),
            UrlPolicy::RaidbotsStatic(RaidbotsStaticCatalogKind::Talents.path()),
            MAX_RAIDBOTS_STATIC_BYTES,
            ttl,
            now_unix_secs,
            cancel,
            transport,
            TalentsCatalog::from_bytes,
        )
    }

    pub fn fetch_equippable_items_full<T: HttpCacheTransport>(
        &mut self,
        transport: &T,
        now_unix_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<CachedValue<Arc<EquippableItemsFullCatalog>>, CdnCacheError> {
        let path = self.raidbots_file_path(RaidbotsStaticCatalogKind::EquippableItemsFull);
        let ttl = self.raidbots_ttl_secs;
        fetch_cdn_entry(
            &mut self.equippable_full,
            &path,
            RaidbotsStaticCatalogKind::EquippableItemsFull.url(),
            UrlPolicy::RaidbotsStatic(RaidbotsStaticCatalogKind::EquippableItemsFull.path()),
            MAX_RAIDBOTS_STATIC_BYTES,
            ttl,
            now_unix_secs,
            cancel,
            transport,
            EquippableItemsFullCatalog::from_bytes,
        )
    }

    pub fn fetch_enchantments<T: HttpCacheTransport>(
        &mut self,
        transport: &T,
        now_unix_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<CachedValue<Arc<EnchantmentsCatalog>>, CdnCacheError> {
        let path = self.raidbots_file_path(RaidbotsStaticCatalogKind::Enchantments);
        let ttl = self.raidbots_ttl_secs;
        fetch_cdn_entry(
            &mut self.enchantments,
            &path,
            RaidbotsStaticCatalogKind::Enchantments.url(),
            UrlPolicy::RaidbotsStatic(RaidbotsStaticCatalogKind::Enchantments.path()),
            MAX_RAIDBOTS_STATIC_BYTES,
            ttl,
            now_unix_secs,
            cancel,
            transport,
            EnchantmentsCatalog::from_bytes,
        )
    }

    pub fn fetch_bonuses<T: HttpCacheTransport>(
        &mut self,
        transport: &T,
        now_unix_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<CachedValue<Arc<BonusesCatalog>>, CdnCacheError> {
        let path = self.raidbots_file_path(RaidbotsStaticCatalogKind::Bonuses);
        let ttl = self.raidbots_ttl_secs;
        fetch_cdn_entry(
            &mut self.bonuses,
            &path,
            RaidbotsStaticCatalogKind::Bonuses.url(),
            UrlPolicy::RaidbotsStatic(RaidbotsStaticCatalogKind::Bonuses.path()),
            MAX_RAIDBOTS_STATIC_BYTES,
            ttl,
            now_unix_secs,
            cancel,
            transport,
            BonusesCatalog::from_bytes,
        )
    }

    pub fn fetch_wago_builds<T: HttpCacheTransport>(
        &mut self,
        transport: &T,
        now_unix_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<CachedValue<Arc<WagoBuildsCatalog>>, CdnCacheError> {
        let path = self.wago_builds_file_path();
        let ttl = self.wago_ttl_secs;
        fetch_cdn_entry(
            &mut self.wago_builds,
            &path,
            WAGO_BUILDS_URL,
            UrlPolicy::WagoBuilds,
            MAX_METADATA_JSON_BYTES,
            ttl,
            now_unix_secs,
            cancel,
            transport,
            WagoBuildsCatalog::from_bytes,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_cdn_entry<T, Tr, P>(
    slot: &mut Option<MemEntry<T>>,
    payload_path: &Path,
    url: &str,
    policy: UrlPolicy<'_>,
    max_bytes: u64,
    ttl_secs: u64,
    now_unix_secs: u64,
    cancel: &AtomicBool,
    transport: &Tr,
    parse_fn: P,
) -> Result<CachedValue<Arc<T>>, CdnCacheError>
where
    Tr: HttpCacheTransport,
    P: Fn(&[u8]) -> Result<T, CdnParseError>,
{
    // 1. Fresh in-memory hit.
    if let Some(mem) = slot.as_ref()
        && is_ttl_fresh(mem.fetched_at_unix_secs, ttl_secs, now_unix_secs)
    {
        return Ok(CachedValue {
            value: Arc::clone(&mem.value),
            source: CacheSource::MemoryHit,
            fetched_at_unix_secs: mem.fetched_at_unix_secs,
            etag: mem.etag.clone(),
        });
    }

    // 2. Inspect disk cache + sidecar metadata, validating payload with the real parser.
    let meta_path = meta_path_for(payload_path);
    let disk_meta: Option<CdnSidecarMeta> = fs::read(&meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let mut disk_valid: Option<(Vec<u8>, T)> = fs::read(payload_path)
        .ok()
        .and_then(|bytes| parse_fn(&bytes).ok().map(|parsed| (bytes, parsed)));

    if let Some(meta) = &disk_meta
        && is_ttl_fresh(meta.fetched_at_unix_secs, ttl_secs, now_unix_secs)
        && let Some((_bytes, parsed)) = disk_valid.take()
    {
        let value = Arc::new(parsed);
        *slot = Some(MemEntry {
            value: Arc::clone(&value),
            fetched_at_unix_secs: meta.fetched_at_unix_secs,
            etag: meta.etag.clone(),
        });
        return Ok(CachedValue {
            value,
            source: CacheSource::DiskHit,
            fetched_at_unix_secs: meta.fetched_at_unix_secs,
            etag: meta.etag.clone(),
        });
    }

    // 3. Stale or missing/corrupt: only send If-None-Match when cached payload exists and parses.
    let if_none_match = if disk_valid.is_some() {
        disk_meta.as_ref().and_then(|m| m.etag.as_deref())
    } else {
        None
    };
    match transport.get_conditional(url, policy, max_bytes, if_none_match, cancel) {
        Ok(HttpCacheResponse::NotModified { etag }) => {
            let (bytes, parsed) = disk_valid.ok_or_else(|| {
                CdnCacheError::Io("received 304 Not Modified without cached payload".into())
            })?;
            let value = Arc::new(parsed);
            let final_etag = etag.or_else(|| disk_meta.as_ref().and_then(|m| m.etag.clone()));
            let updated_meta = CdnSidecarMeta {
                etag: final_etag.clone(),
                fetched_at_unix_secs: now_unix_secs,
                ttl_secs,
                sha256: sha256_hex(&bytes),
            };
            let meta_bytes = serde_json::to_vec_pretty(&updated_meta)
                .map_err(|e| CdnCacheError::Io(e.to_string()))?;
            write_atomic_bytes(&meta_path, &meta_bytes).map_err(CdnCacheError::Io)?;
            *slot = Some(MemEntry {
                value: Arc::clone(&value),
                fetched_at_unix_secs: now_unix_secs,
                etag: final_etag.clone(),
            });
            Ok(CachedValue {
                value,
                source: CacheSource::Revalidated304,
                fetched_at_unix_secs: now_unix_secs,
                etag: final_etag,
            })
        }
        Ok(HttpCacheResponse::Ok { body, etag }) => {
            // Validate/parse strictly BEFORE touching disk so corrupt payloads never clobber cache.
            let parsed = parse_fn(&body).map_err(CdnCacheError::Parse)?;
            let value = Arc::new(parsed);
            let meta = CdnSidecarMeta {
                etag: etag.clone(),
                fetched_at_unix_secs: now_unix_secs,
                ttl_secs,
                sha256: sha256_hex(&body),
            };
            let meta_bytes =
                serde_json::to_vec_pretty(&meta).map_err(|e| CdnCacheError::Io(e.to_string()))?;
            write_atomic_bytes(payload_path, &body).map_err(CdnCacheError::Io)?;
            write_atomic_bytes(&meta_path, &meta_bytes).map_err(CdnCacheError::Io)?;
            *slot = Some(MemEntry {
                value: Arc::clone(&value),
                fetched_at_unix_secs: now_unix_secs,
                etag: etag.clone(),
            });
            Ok(CachedValue {
                value,
                source: CacheSource::NetworkFresh,
                fetched_at_unix_secs: now_unix_secs,
                etag,
            })
        }
        Err(fetch_err) => {
            // Graceful offline fallback when a valid stale cached copy exists on disk.
            if !matches!(fetch_err, FetchError::Cancelled)
                && let Some((_bytes, parsed)) = disk_valid
            {
                let value = Arc::new(parsed);
                let fetched_at = disk_meta
                    .as_ref()
                    .map(|m| m.fetched_at_unix_secs)
                    .unwrap_or(0);
                let etag = disk_meta.and_then(|m| m.etag);
                *slot = Some(MemEntry {
                    value: Arc::clone(&value),
                    fetched_at_unix_secs: fetched_at,
                    etag: etag.clone(),
                });
                return Ok(CachedValue {
                    value,
                    source: CacheSource::OfflineFallback,
                    fetched_at_unix_secs: fetched_at,
                    etag,
                });
            }
            Err(CdnCacheError::Fetch(fetch_err))
        }
    }
}

// ---------------------------------------------------------------------------
// R11 — Bloodmallet Live JSON Cache (>= 12h TTL + status=="error" guard)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum BloodmalletCacheError {
    Fetch(FetchError),
    Chart(BloodmalletError),
    Io(String),
}

impl fmt::Display for BloodmalletCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BloodmalletCacheError::Fetch(e) => write!(f, "Bloodmallet fetch failed: {e}"),
            BloodmalletCacheError::Chart(e) => write!(f, "{e}"),
            BloodmalletCacheError::Io(e) => write!(f, "Bloodmallet cache I/O failed: {e}"),
        }
    }
}

impl std::error::Error for BloodmalletCacheError {}

/// Disk + memory cache for Bloodmallet charts enforcing `>= 12h` TTL and HTTP 200 error guards.
pub struct BloodmalletCache {
    root: PathBuf,
    policy: BloodmalletCachePolicy,
    mem: HashMap<BloodmalletChartKey, MemEntry<BloodmalletChart>>,
}

impl BloodmalletCache {
    pub fn new(cache_root: PathBuf, policy: BloodmalletCachePolicy) -> Self {
        Self {
            root: cache_root,
            policy,
            mem: HashMap::new(),
        }
    }

    pub fn default_12h(cache_root: PathBuf) -> Self {
        Self::new(cache_root, BloodmalletCachePolicy::default_12h())
    }

    pub fn policy(&self) -> BloodmalletCachePolicy {
        self.policy
    }

    pub fn chart_file_path(&self, key: &BloodmalletChartKey) -> PathBuf {
        self.root
            .join("bloodmallet")
            .join(format!("{}.json", key.cache_stem()))
    }

    pub fn fetch_chart<T: HttpCacheTransport>(
        &mut self,
        key: &BloodmalletChartKey,
        transport: &T,
        now_unix_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<CachedValue<Arc<BloodmalletChart>>, BloodmalletCacheError> {
        // 1. Fresh in-memory hit (enforcing >= 12h policy).
        if let Some(mem) = self.mem.get(key)
            && self
                .policy
                .is_fresh(mem.fetched_at_unix_secs, now_unix_secs)
        {
            return Ok(CachedValue {
                value: Arc::clone(&mem.value),
                source: CacheSource::MemoryHit,
                fetched_at_unix_secs: mem.fetched_at_unix_secs,
                etag: mem.etag.clone(),
            });
        }

        // 2. Inspect disk cache + sidecar metadata, validating payload with the real parser.
        let payload_path = self.chart_file_path(key);
        let meta_path = meta_path_for(&payload_path);
        let disk_meta: Option<BloodmalletSidecarMeta> = fs::read(&meta_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let mut disk_valid: Option<(Vec<u8>, BloodmalletChart)> =
            fs::read(&payload_path).ok().and_then(|bytes| {
                parse_bloodmallet_chart(key.chart, &bytes)
                    .ok()
                    .map(|chart| (bytes, chart))
            });

        if let Some(meta) = &disk_meta
            && self
                .policy
                .is_fresh(meta.fetched_at_unix_secs, now_unix_secs)
            && let Some((_bytes, chart)) = disk_valid.take()
        {
            let value = Arc::new(chart);
            self.mem.insert(
                key.clone(),
                MemEntry {
                    value: Arc::clone(&value),
                    fetched_at_unix_secs: meta.fetched_at_unix_secs,
                    etag: meta.etag.clone(),
                },
            );
            return Ok(CachedValue {
                value,
                source: CacheSource::DiskHit,
                fetched_at_unix_secs: meta.fetched_at_unix_secs,
                etag: meta.etag.clone(),
            });
        }

        // 3. Stale or missing/corrupt: only send If-None-Match when cached payload exists and parses.
        let url = key.url();
        let if_none_match = if disk_valid.is_some() {
            disk_meta.as_ref().and_then(|m| m.etag.as_deref())
        } else {
            None
        };
        match transport.get_conditional(
            &url,
            UrlPolicy::BloodmalletChart,
            MAX_METADATA_JSON_BYTES,
            if_none_match,
            cancel,
        ) {
            Ok(HttpCacheResponse::NotModified { etag }) => {
                let (bytes, chart) = disk_valid.ok_or_else(|| {
                    BloodmalletCacheError::Io(
                        "received 304 Not Modified without cached Bloodmallet chart".into(),
                    )
                })?;
                let final_etag = etag.or_else(|| disk_meta.as_ref().and_then(|m| m.etag.clone()));
                let updated_meta = BloodmalletSidecarMeta {
                    key: key.clone(),
                    simc_hash: chart.simc_hash().to_string(),
                    etag: final_etag.clone(),
                    fetched_at_unix_secs: now_unix_secs,
                    ttl_secs: self.policy.ttl_secs(),
                    sha256: sha256_hex(&bytes),
                };
                let meta_bytes = serde_json::to_vec_pretty(&updated_meta)
                    .map_err(|e| BloodmalletCacheError::Io(e.to_string()))?;
                write_atomic_bytes(&meta_path, &meta_bytes).map_err(BloodmalletCacheError::Io)?;
                let value = Arc::new(chart);
                self.mem.insert(
                    key.clone(),
                    MemEntry {
                        value: Arc::clone(&value),
                        fetched_at_unix_secs: now_unix_secs,
                        etag: final_etag.clone(),
                    },
                );
                Ok(CachedValue {
                    value,
                    source: CacheSource::Revalidated304,
                    fetched_at_unix_secs: now_unix_secs,
                    etag: final_etag,
                })
            }
            Ok(HttpCacheResponse::Ok { body, etag }) => {
                // Mandatory guard: parse_bloodmallet_chart rejects status=="error" even on HTTP 200
                // BEFORE any disk write, preserving any prior valid cached file.
                let chart = parse_bloodmallet_chart(key.chart, &body)
                    .map_err(BloodmalletCacheError::Chart)?;
                let meta = BloodmalletSidecarMeta {
                    key: key.clone(),
                    simc_hash: chart.simc_hash().to_string(),
                    etag: etag.clone(),
                    fetched_at_unix_secs: now_unix_secs,
                    ttl_secs: self.policy.ttl_secs(),
                    sha256: sha256_hex(&body),
                };
                let meta_bytes = serde_json::to_vec_pretty(&meta)
                    .map_err(|e| BloodmalletCacheError::Io(e.to_string()))?;
                write_atomic_bytes(&payload_path, &body).map_err(BloodmalletCacheError::Io)?;
                write_atomic_bytes(&meta_path, &meta_bytes).map_err(BloodmalletCacheError::Io)?;
                let value = Arc::new(chart);
                self.mem.insert(
                    key.clone(),
                    MemEntry {
                        value: Arc::clone(&value),
                        fetched_at_unix_secs: now_unix_secs,
                        etag: etag.clone(),
                    },
                );
                Ok(CachedValue {
                    value,
                    source: CacheSource::NetworkFresh,
                    fetched_at_unix_secs: now_unix_secs,
                    etag,
                })
            }
            Err(fetch_err) => {
                if !matches!(fetch_err, FetchError::Cancelled)
                    && let Some((_bytes, chart)) = disk_valid
                {
                    let fetched_at = disk_meta
                        .as_ref()
                        .map(|m| m.fetched_at_unix_secs)
                        .unwrap_or(0);
                    let etag = disk_meta.and_then(|m| m.etag);
                    let value = Arc::new(chart);
                    self.mem.insert(
                        key.clone(),
                        MemEntry {
                            value: Arc::clone(&value),
                            fetched_at_unix_secs: fetched_at,
                            etag: etag.clone(),
                        },
                    );
                    return Ok(CachedValue {
                        value,
                        source: CacheSource::OfflineFallback,
                        fetched_at_unix_secs: fetched_at,
                        etag,
                    });
                }
                Err(BloodmalletCacheError::Fetch(fetch_err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_http::validate_https_url;
    use engine::bloodmallet::{BLOODMALLET_MIN_CACHE_TTL_SECS, BloodmalletChartKind};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct MockTransport {
        responses: RefCell<VecDeque<Result<HttpCacheResponse, FetchError>>>,
        seen_urls: RefCell<Vec<String>>,
        seen_inm: RefCell<Vec<Option<String>>>,
    }

    impl MockTransport {
        fn new(responses: Vec<Result<HttpCacheResponse, FetchError>>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                seen_urls: RefCell::new(Vec::new()),
                seen_inm: RefCell::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.seen_urls.borrow().len()
        }
    }

    impl HttpCacheTransport for MockTransport {
        fn get_conditional(
            &self,
            url: &str,
            policy: UrlPolicy<'_>,
            _max_bytes: u64,
            if_none_match: Option<&str>,
            _cancel: &AtomicBool,
        ) -> Result<HttpCacheResponse, FetchError> {
            // Enforce real URL policy inside offline mock transport too.
            validate_https_url(url, policy).map_err(FetchError::Policy)?;
            self.seen_urls.borrow_mut().push(url.to_string());
            self.seen_inm
                .borrow_mut()
                .push(if_none_match.map(ToString::to_string));
            self.responses
                .borrow_mut()
                .pop_front()
                .expect("unexpected extra mock transport call")
        }
    }

    fn temp_cache_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nem_sim_coach_cdn_cache_{label}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const TALENTS_JSON: &[u8] = br#"[{
        "traitTreeId": 793,
        "className": "Druid",
        "classId": 11,
        "specName": "Balance",
        "specId": 102,
        "treeHash": "4330dca1f4084b8ff5e0acf316a7bc0c",
        "pointLevels": {"class": [82, 85, 88]},
        "fullNodeOrder": [1, 2, 3]
    }]"#;

    const EQUIPPABLE_FULL_JSON: &[u8] = br#"[{
        "id": 25,
        "name": "Worn Shortsword",
        "icon": "inv_sword_04",
        "quality": 1,
        "itemClass": 2,
        "itemSubClass": 7,
        "inventoryType": 21,
        "itemLevel": 1,
        "expansion": 0
    }]"#;

    const ENCHANTMENTS_JSON: &[u8] = br#"[{
        "id": 3368,
        "displayName": "Rune of the Fallen Crusader",
        "spellId": 53344,
        "spellIcon": "spell_holy_blessingofstrength",
        "tokenizedName": "rune_of_the_fallen_crusader",
        "equipRequirements": {"itemClass": 2, "itemSubClassMask": 189939, "invTypeMask": 0},
        "categoryId": 210,
        "categoryName": "Runes"
    }]"#;

    const BONUSES_JSON: &[u8] = br#"{
        "1": {
            "id": 1,
            "rawStats": [{"stat": 7, "amount": 15789, "name": "Sta"}],
            "stats": "100% Sta [1.5789]",
            "tag": "Heroic"
        }
    }"#;

    const WAGO_JSON: &[u8] = br#"{
        "wow": [{
            "product": "wow",
            "version": "12.1.7.71586",
            "created_at": "2026-12-18 22:52:02",
            "build_config": "33705b012b953d21be161436f5bdec70",
            "is_bgdl": false
        }]
    }"#;

    const BM_TRINKETS_JSON: &[u8] = br#"{
        "class_id": 4,
        "spec_id": 261,
        "data_type": "trinkets",
        "title": "Trinkets | Subtlety Rogue",
        "subtitle": "MID2",
        "timestamp": "2026-12-23 03:27",
        "simc_settings": {
            "fight_style": "castingpatchwerk",
            "iterations": "60000",
            "ptr": "0",
            "simc_hash": "518c670",
            "target_error": "0.1",
            "tier": "MID2"
        },
        "simulated_steps": [344, 292],
        "sorted_data_keys": ["Algeth'ar Puzzle Box"],
        "item_ids": {"Algeth'ar Puzzle Box": 193701},
        "data_active": {"Algeth'ar Puzzle Box": true},
        "data_sources": {"Algeth'ar Puzzle Box": "Dungeon"},
        "data": {"Algeth'ar Puzzle Box": {"292": 244154, "344": 253683}}
    }"#;

    const BM_HTTP_200_ERROR_JSON: &[u8] =
        br#"{"status": "error", "message": "No standard chart with these values found."}"#;

    #[test]
    fn r7_cache_supports_memory_hit_disk_hit_etag_304_and_offline_fallback() {
        let dir = temp_cache_dir("r7_lifecycle");
        let cancel = AtomicBool::new(false);
        let t0 = 1_700_000_000u64;

        let transport = MockTransport::new(vec![
            Ok(HttpCacheResponse::Ok {
                body: TALENTS_JSON.to_vec(),
                etag: Some("\"etag-v1\"".into()),
            }),
            Ok(HttpCacheResponse::NotModified {
                etag: Some("\"etag-v1\"".into()),
            }),
            Err(FetchError::Transport("offline".into())),
        ]);

        let mut cache = RaidbotsWagoCache::with_ttls(dir.clone(), 3600, 600);

        // 1. Cold fetch -> NetworkFresh
        let first = cache.fetch_talents(&transport, t0, &cancel).unwrap();
        assert_eq!(first.source, CacheSource::NetworkFresh);
        assert_eq!(
            first.value.tree_hash(102),
            Some("4330dca1f4084b8ff5e0acf316a7bc0c")
        );
        assert_eq!(transport.call_count(), 1);

        // 2. Within TTL -> MemoryHit (zero transport calls)
        let second = cache.fetch_talents(&transport, t0 + 1800, &cancel).unwrap();
        assert_eq!(second.source, CacheSource::MemoryHit);
        assert_eq!(transport.call_count(), 1);

        // 3. New cache instance within TTL -> DiskHit (zero transport calls)
        let mut cache2 = RaidbotsWagoCache::with_ttls(dir.clone(), 3600, 600);
        let third = cache2
            .fetch_talents(&transport, t0 + 1800, &cancel)
            .unwrap();
        assert_eq!(third.source, CacheSource::DiskHit);
        assert_eq!(transport.call_count(), 1);

        // 4. Expired -> sends If-None-Match ETag -> 304 Not Modified -> Revalidated304
        let fourth = cache2
            .fetch_talents(&transport, t0 + 7200, &cancel)
            .unwrap();
        assert_eq!(fourth.source, CacheSource::Revalidated304);
        assert_eq!(transport.call_count(), 2);
        assert_eq!(
            transport.seen_inm.borrow()[1].as_deref(),
            Some("\"etag-v1\"")
        );

        // 5. Expired again + transport failure -> graceful OfflineFallback from disk
        let fifth = cache2
            .fetch_talents(&transport, t0 + 20_000, &cancel)
            .unwrap();
        assert_eq!(fifth.source, CacheSource::OfflineFallback);
        assert_eq!(fifth.value.spec_count(), 1);
        assert_eq!(transport.call_count(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_cache_fetches_all_four_raidbots_catalogs_and_wago_builds_offline() {
        let dir = temp_cache_dir("r7_all_catalogs");
        let cancel = AtomicBool::new(false);
        let t0 = 1_700_000_000u64;

        let transport = MockTransport::new(vec![
            Ok(HttpCacheResponse::Ok {
                body: TALENTS_JSON.to_vec(),
                etag: Some("\"t1\"".into()),
            }),
            Ok(HttpCacheResponse::Ok {
                body: EQUIPPABLE_FULL_JSON.to_vec(),
                etag: Some("\"e1\"".into()),
            }),
            Ok(HttpCacheResponse::Ok {
                body: ENCHANTMENTS_JSON.to_vec(),
                etag: Some("\"enc1\"".into()),
            }),
            Ok(HttpCacheResponse::Ok {
                body: BONUSES_JSON.to_vec(),
                etag: Some("\"b1\"".into()),
            }),
            Ok(HttpCacheResponse::Ok {
                body: WAGO_JSON.to_vec(),
                etag: None,
            }),
        ]);

        let mut cache = RaidbotsWagoCache::new(dir.clone());
        assert_eq!(
            cache
                .fetch_talents(&transport, t0, &cancel)
                .unwrap()
                .value
                .spec_count(),
            1
        );
        assert_eq!(
            cache
                .fetch_equippable_items_full(&transport, t0, &cancel)
                .unwrap()
                .value
                .get(25)
                .unwrap()
                .name,
            "Worn Shortsword"
        );
        assert_eq!(
            cache
                .fetch_enchantments(&transport, t0, &cancel)
                .unwrap()
                .value
                .by_id(3368)
                .unwrap()
                .spell_id,
            53344
        );
        assert_eq!(
            cache
                .fetch_bonuses(&transport, t0, &cancel)
                .unwrap()
                .value
                .get(1)
                .unwrap()
                .tag
                .as_deref(),
            Some("Heroic")
        );
        assert_eq!(
            cache
                .fetch_wago_builds(&transport, t0, &cancel)
                .unwrap()
                .value
                .latest_retail()
                .unwrap()
                .version,
            "12.1.7.71586"
        );
        assert_eq!(transport.call_count(), 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r11_bloodmallet_cache_enforces_12h_ttl_and_rejects_http_200_error_without_clobbering() {
        let dir = temp_cache_dir("r11_bloodmallet");
        let cancel = AtomicBool::new(false);
        let t0 = 1_700_000_000u64;

        let key = BloodmalletChartKey::new(
            BloodmalletChartKind::Trinkets,
            "castingpatchwerk",
            "rogue",
            "subtlety",
        )
        .unwrap();

        let transport = MockTransport::new(vec![
            // Call 1: valid chart
            Ok(HttpCacheResponse::Ok {
                body: BM_TRINKETS_JSON.to_vec(),
                etag: Some("\"bm-v1\"".into()),
            }),
            // Call 2 (after 12h expiry): HTTP 200 with status=="error"
            Ok(HttpCacheResponse::Ok {
                body: BM_HTTP_200_ERROR_JSON.to_vec(),
                etag: None,
            }),
            // Call 3 (offline): must still recover the un-clobbered valid chart from disk!
            Err(FetchError::Transport("network unreachable".into())),
        ]);

        let mut cache = BloodmalletCache::default_12h(dir.clone());

        // 1. Cold fetch succeeds
        let first = cache.fetch_chart(&key, &transport, t0, &cancel).unwrap();
        assert_eq!(first.source, CacheSource::NetworkFresh);
        assert_eq!(first.value.simc_hash(), "518c670");
        assert_eq!(transport.call_count(), 1);

        // 2. At t0 + 11h59m59s (43,199s) -> MUST be a cache hit (zero network calls!)
        let hit = cache
            .fetch_chart(
                &key,
                &transport,
                t0 + BLOODMALLET_MIN_CACHE_TTL_SECS - 1,
                &cancel,
            )
            .unwrap();
        assert_eq!(hit.source, CacheSource::MemoryHit);
        assert_eq!(transport.call_count(), 1);

        // 3. Fresh cache instance at t0 + 43,199s -> DiskHit (zero network calls!)
        let mut cache2 = BloodmalletCache::default_12h(dir.clone());
        let disk_hit = cache2
            .fetch_chart(
                &key,
                &transport,
                t0 + BLOODMALLET_MIN_CACHE_TTL_SECS - 1,
                &cancel,
            )
            .unwrap();
        assert_eq!(disk_hit.source, CacheSource::DiskHit);
        assert_eq!(transport.call_count(), 1);

        // 4. At t0 + 12h (43,200s) -> expired -> transport returns HTTP 200 status=="error"
        //    MUST return BloodmalletError::ApiError and MUST NOT overwrite valid disk cache!
        let err = cache2
            .fetch_chart(
                &key,
                &transport,
                t0 + BLOODMALLET_MIN_CACHE_TTL_SECS,
                &cancel,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            BloodmalletCacheError::Chart(BloodmalletError::ApiError { .. })
        ));
        assert_eq!(transport.call_count(), 2);

        // 5. Subsequent offline attempt still recovers the original valid cached chart from disk
        //    (proving the HTTP 200 error payload did NOT clobber the cached file).
        let fallback = cache2
            .fetch_chart(
                &key,
                &transport,
                t0 + BLOODMALLET_MIN_CACHE_TTL_SECS + 60,
                &cancel,
            )
            .unwrap();
        assert_eq!(fallback.source, CacheSource::OfflineFallback);
        assert_eq!(fallback.value.simc_hash(), "518c670");
        assert_eq!(transport.call_count(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r11_bloodmallet_cache_never_caches_initial_http_200_error_payload() {
        let dir = temp_cache_dir("r11_no_cache_error");
        let cancel = AtomicBool::new(false);
        let t0 = 1_700_000_000u64;

        let key = BloodmalletChartKey::new(
            BloodmalletChartKind::Trinkets,
            "hecticaddcleave",
            "rogue",
            "subtlety",
        )
        .unwrap();

        let transport = MockTransport::new(vec![Ok(HttpCacheResponse::Ok {
            body: BM_HTTP_200_ERROR_JSON.to_vec(),
            etag: None,
        })]);

        let mut cache = BloodmalletCache::default_12h(dir.clone());
        let err = cache
            .fetch_chart(&key, &transport, t0, &cancel)
            .unwrap_err();
        assert!(matches!(
            err,
            BloodmalletCacheError::Chart(BloodmalletError::ApiError { .. })
        ));
        assert!(
            !cache.chart_file_path(&key).exists(),
            "HTTP 200 status==error payload must never be written to disk cache"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_cache_omits_if_none_match_and_self_heals_when_payload_missing_or_corrupt() {
        let dir = temp_cache_dir("r7_self_heal");
        let cancel = AtomicBool::new(false);
        let t0 = 1_700_000_000u64;

        let transport = MockTransport::new(vec![
            // Call 1: seed valid cache with ETag
            Ok(HttpCacheResponse::Ok {
                body: TALENTS_JSON.to_vec(),
                etag: Some("\"etag-v1\"".into()),
            }),
            // Call 2: self-heal after payload deleted on disk
            Ok(HttpCacheResponse::Ok {
                body: TALENTS_JSON.to_vec(),
                etag: Some("\"etag-v1\"".into()),
            }),
            // Call 3: self-heal after payload corrupted on disk
            Ok(HttpCacheResponse::Ok {
                body: TALENTS_JSON.to_vec(),
                etag: Some("\"etag-v2\"".into()),
            }),
        ]);

        let mut cache = RaidbotsWagoCache::with_ttls(dir.clone(), 3600, 600);
        let payload_path = cache.raidbots_file_path(RaidbotsStaticCatalogKind::Talents);

        // 1. Seed disk cache + sidecar metadata with stored ETag.
        let seeded = cache.fetch_talents(&transport, t0, &cancel).unwrap();
        assert_eq!(seeded.source, CacheSource::NetworkFresh);
        assert_eq!(transport.seen_inm.borrow()[0], None);

        // 2. Delete cached payload while keeping .meta.json (with stored ETag) intact.
        fs::remove_file(&payload_path).unwrap();
        assert!(!payload_path.exists());
        assert!(meta_path_for(&payload_path).exists());

        let mut cache_missing = RaidbotsWagoCache::with_ttls(dir.clone(), 3600, 600);
        let healed_missing = cache_missing
            .fetch_talents(&transport, t0 + 7200, &cancel)
            .unwrap();
        assert_eq!(healed_missing.source, CacheSource::NetworkFresh);
        assert_eq!(healed_missing.value.spec_count(), 1);
        assert_eq!(
            transport.seen_inm.borrow()[1],
            None,
            "missing R7 payload must omit If-None-Match"
        );
        assert!(payload_path.exists());

        // 3. Corrupt cached payload on disk while keeping .meta.json (with stored ETag) intact.
        fs::write(&payload_path, b"{\"corrupt\": [").unwrap();

        let mut cache_corrupt = RaidbotsWagoCache::with_ttls(dir.clone(), 3600, 600);
        let healed_corrupt = cache_corrupt
            .fetch_talents(&transport, t0 + 14_400, &cancel)
            .unwrap();
        assert_eq!(healed_corrupt.source, CacheSource::NetworkFresh);
        assert_eq!(healed_corrupt.value.spec_count(), 1);
        assert_eq!(
            transport.seen_inm.borrow()[2],
            None,
            "corrupt R7 payload must omit If-None-Match"
        );

        // 4. Subsequent fresh cache instance hits disk cleanly with zero extra transport calls.
        let mut cache_verify = RaidbotsWagoCache::with_ttls(dir.clone(), 3600, 600);
        let disk_hit = cache_verify
            .fetch_talents(&transport, t0 + 14_500, &cancel)
            .unwrap();
        assert_eq!(disk_hit.source, CacheSource::DiskHit);
        assert_eq!(transport.call_count(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r11_bloodmallet_cache_omits_if_none_match_and_self_heals_when_payload_missing_or_corrupt() {
        let dir = temp_cache_dir("r11_self_heal");
        let cancel = AtomicBool::new(false);
        let t0 = 1_700_000_000u64;

        let key = BloodmalletChartKey::new(
            BloodmalletChartKind::Trinkets,
            "castingpatchwerk",
            "rogue",
            "subtlety",
        )
        .unwrap();

        let transport = MockTransport::new(vec![
            // Call 1: seed valid cache with ETag
            Ok(HttpCacheResponse::Ok {
                body: BM_TRINKETS_JSON.to_vec(),
                etag: Some("\"bm-v1\"".into()),
            }),
            // Call 2: self-heal after payload deleted on disk
            Ok(HttpCacheResponse::Ok {
                body: BM_TRINKETS_JSON.to_vec(),
                etag: Some("\"bm-v1\"".into()),
            }),
            // Call 3: self-heal after payload corrupted on disk
            Ok(HttpCacheResponse::Ok {
                body: BM_TRINKETS_JSON.to_vec(),
                etag: Some("\"bm-v2\"".into()),
            }),
        ]);

        let mut cache = BloodmalletCache::default_12h(dir.clone());
        let payload_path = cache.chart_file_path(&key);

        // 1. Seed disk cache + sidecar metadata with stored ETag.
        let seeded = cache.fetch_chart(&key, &transport, t0, &cancel).unwrap();
        assert_eq!(seeded.source, CacheSource::NetworkFresh);
        assert_eq!(transport.seen_inm.borrow()[0], None);

        // 2. Delete cached payload while keeping .meta.json (with stored ETag) intact.
        fs::remove_file(&payload_path).unwrap();
        assert!(!payload_path.exists());
        assert!(meta_path_for(&payload_path).exists());

        let mut cache_missing = BloodmalletCache::default_12h(dir.clone());
        let healed_missing = cache_missing
            .fetch_chart(
                &key,
                &transport,
                t0 + BLOODMALLET_MIN_CACHE_TTL_SECS,
                &cancel,
            )
            .unwrap();
        assert_eq!(healed_missing.source, CacheSource::NetworkFresh);
        assert_eq!(healed_missing.value.simc_hash(), "518c670");
        assert_eq!(
            transport.seen_inm.borrow()[1],
            None,
            "missing R11 payload must omit If-None-Match"
        );
        assert!(payload_path.exists());

        // 3. Corrupt cached payload on disk while keeping .meta.json (with stored ETag) intact.
        fs::write(&payload_path, b"not valid json").unwrap();

        let mut cache_corrupt = BloodmalletCache::default_12h(dir.clone());
        let healed_corrupt = cache_corrupt
            .fetch_chart(
                &key,
                &transport,
                t0 + 2 * BLOODMALLET_MIN_CACHE_TTL_SECS,
                &cancel,
            )
            .unwrap();
        assert_eq!(healed_corrupt.source, CacheSource::NetworkFresh);
        assert_eq!(healed_corrupt.value.simc_hash(), "518c670");
        assert_eq!(
            transport.seen_inm.borrow()[2],
            None,
            "corrupt R11 payload must omit If-None-Match"
        );

        // 4. Subsequent fresh cache instance hits disk cleanly with zero extra transport calls.
        let mut cache_verify = BloodmalletCache::default_12h(dir.clone());
        let disk_hit = cache_verify
            .fetch_chart(
                &key,
                &transport,
                t0 + 2 * BLOODMALLET_MIN_CACHE_TTL_SECS + 60,
                &cancel,
            )
            .unwrap();
        assert_eq!(disk_hit.source, CacheSource::DiskHit);
        assert_eq!(transport.call_count(), 3);

        let _ = fs::remove_dir_all(&dir);
    }
}
