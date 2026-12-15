use crate::generators;
use crate::master_history::{self, MasterSnapshot};
use crate::resource_storage;
use crate::store::{self, StoreFile};
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use flate2::write::GzEncoder;
use flate2::Compression;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::warn;

/// Where the Global set is served. Each region has a path of its own; the paths directly below
/// `/resources` from before the split keep serving Global for older clients.
pub const GLOBAL_RESOURCE_PATH: &str = "/resources/en";

/// Where the JP set is served, beside Global's.
pub const JP_RESOURCE_PATH: &str = "/resources/jp";

/// The folder of the data directory that holds the JP set.
const JP_DATA_FOLDER: &str = "jp";

/// The JP master's file name below the JP set's `current/` and `<version>/` paths.
pub const JP_MASTER_FILE: &str = "master.mdb.gz";

/// Bump when the JP set's contents change without any of its inputs changing, so sets already
/// on disk are regenerated on the next deploy.
const JP_SET_FORMAT: &str = "2";

const PUBLIC_TIMELINE_GZIP_BUDGET: u64 = 300 * 1024;
const PLANNER_MANIFEST_GZIP_BUDGET: usize = 10 * 1024;
const PLANNER_INITIAL_GZIP_BUDGET: u64 = 150 * 1024;
const PLANNER_GACHA_SHARD_GZIP_BUDGET: u64 = 100 * 1024;
static GENERATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceManifest {
    pub version: String,
    pub generated_at: String,
    pub base_path: String,
    pub master: MasterInfo,
    /// Present when an unreleased Global CDN master is staged ahead of the live app version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preliminary_master: Option<PreliminaryMasterInfo>,
    /// The hash of each input the version is named after.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
    pub artifacts: Vec<ResourceArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterInfo {
    pub marker: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreliminaryMasterInfo {
    pub marker: String,
    pub resource_version: String,
    pub live_resource_version: String,
    pub detected_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdn_last_modified: Option<String>,
    pub sha256: String,
    pub short_hash: String,
    pub path: String,
    pub current_path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceArtifact {
    pub name: String,
    pub path: String,
    pub current_path: String,
    pub content_type: String,
    pub content_encoding: String,
    pub etag: String,
    pub sha256: String,
    pub json_bytes: u64,
    pub gzip_bytes: u64,
}

/// The JP master the planner reads its rewards from. It is set only to refresh the bundled
/// reward catalogue; without it the planner reads the catalogue.
fn planner_jp_master() -> Result<Option<PathBuf>> {
    let Some(path) = std::env::var_os("JP_MASTER_PATH").map(PathBuf::from) else {
        return Ok(None);
    };
    ensure!(
        path.is_file(),
        "JP_MASTER_PATH points to a missing file: {}",
        path.display(),
    );
    Ok(Some(path))
}

/// The JP master the Global set reads Japanese names and JP's banners from: the one the server
/// keeps beside the Global master, or JP_MASTER_PATH when that is set.
fn names_jp_master(master_path: &Path) -> Option<PathBuf> {
    std::env::var_os("JP_MASTER_PATH")
        .map(PathBuf::from)
        .or_else(|| Some(crate::master_fetch::jpMasterPath(master_path)))
        .filter(|path| path.is_file())
}

fn open_jp_master(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open JP SQLite master at {}", path.display()))
}

fn file_sha256(path: &Path) -> Result<String> {
    Ok(sha256_hex(&fs::read(path).with_context(|| {
        format!("failed to read {}", path.display())
    })?))
}

/// The version the Global set would get from the masters and bundled data on disk now, so a
/// refresh can tell whether anything it reads changed.
pub fn resources_version(master_path: &Path) -> Result<String> {
    store::requireLoaded()?;
    let master_sha256 = file_sha256(master_path)?;
    let marker = read_master_marker(master_path)
        .unwrap_or_else(|| format!("master-{}", &master_sha256[..12]));
    let (version, _) = global_version(master_path, &marker, &master_sha256)?;
    Ok(version)
}

/// The Global version and the hashes of everything it is generated from: the master, the JP data
/// the timeline reads (the news archive, the timeline's store files and the JP master the server
/// keeps), the course, planner and geometry data, and the planner's JP rewards.
fn global_version(
    master_path: &Path,
    marker: &str,
    master_sha256: &str,
) -> Result<(String, BTreeMap<String, String>)> {
    let mut inputs = BTreeMap::new();
    inputs.insert("profile".to_string(), generators::profile::versionHash());
    inputs.insert("training".to_string(), generators::training::versionHash());
    inputs.insert(
        "timeline".to_string(),
        generators::timeline::version_hash()?,
    );
    inputs.insert(
        "jp_events".to_string(),
        generators::jp_events::version_hash(),
    );
    let mut timeline_lists = Sha256::new();
    for file in [
        StoreFile::TimelineCharacterBanners,
        StoreFile::TimelineSupportBanners,
        StoreFile::TimelinePaidBanners,
        StoreFile::TimelineStoryEvents,
        StoreFile::TimelineChampionsMeeting,
        StoreFile::TimelineLegendRaces,
    ] {
        timeline_lists.update(store::bytes(file));
    }
    inputs.insert(
        "timeline_lists".to_string(),
        hex::encode(timeline_lists.finalize()),
    );
    if let Some(path) = names_jp_master(master_path) {
        inputs.insert("jp_names_master".to_string(), file_sha256(&path)?);
    }
    inputs.insert(
        "courses".to_string(),
        generators::simulator_courses::version_hash(),
    );
    inputs.insert("planner".to_string(), generators::planner::version_hash());
    inputs.insert(
        "geometry".to_string(),
        generators::simulator_course_geometry::version_hash()?,
    );
    match planner_jp_master()? {
        Some(path) => inputs.insert("jp_master".to_string(), file_sha256(&path)?),
        None => inputs.insert(
            "jp_catalog".to_string(),
            generators::planner::jp_master_reward_catalog_version_hash(),
        ),
    };
    inputs.insert("master".to_string(), master_sha256.to_string());
    if let Some(early) = crate::master_fetch::localEarlyMaster(master_path) {
        inputs.insert(
            "early_master".to_string(),
            format!(
                "{}:{}",
                early.meta.resource_version,
                file_sha256(&early.path)?
            ),
        );
    }
    Ok((versionName(marker, &inputs), inputs))
}

/// `<marker>-<hash>`, the hash covering every input by name, so a change to any of them names a
/// new version while the name stays short enough for Windows paths.
#[allow(non_snake_case)]
fn versionName(marker: &str, inputs: &BTreeMap<String, String>) -> String {
    let mut digest = Sha256::new();
    for (name, hash) in inputs {
        digest.update(format!("{name}={hash}\n"));
    }
    let hash = hex::encode(digest.finalize());
    sanitize_version(&format!("{marker}-{}", &hash[..12]))
}

pub fn generate_resources(
    master_path: &Path,
    out_dir: &Path,
    write_json: bool,
) -> Result<ResourceManifest> {
    store::requireLoaded()?;
    // Background refreshers publish complete exports in order.
    let _generation = lockGeneration()?;
    let jp_master_path = planner_jp_master()?;
    let jp_connection = jp_master_path.as_deref().map(open_jp_master).transpose()?;
    let jp_names_connection = names_jp_master(master_path)
        .as_deref()
        .map(open_jp_master)
        .transpose()?;
    let early_master = crate::master_fetch::localEarlyMaster(master_path);
    let early_connection = early_master
        .as_ref()
        .map(|early| open_jp_master(&early.path))
        .transpose()?;
    let master_bytes = fs::read(master_path)
        .with_context(|| format!("failed to read master at {}", master_path.display()))?;
    let master_sha256 = sha256_hex(&master_bytes);
    let marker = read_master_marker(master_path)
        .unwrap_or_else(|| format!("master-{}", &master_sha256[..12]));
    let (version, inputs) = global_version(master_path, &marker, &master_sha256)?;
    // Read before this export replaces it, so the release history can diff against its master.
    let previous_manifest = read_manifest(out_dir).ok();
    let version_dir = out_dir.join(&version);
    fs::create_dir_all(&version_dir)
        .with_context(|| format!("failed to create {}", version_dir.display()))?;

    // Generate against these exact bytes even if the live master is refreshed meanwhile.
    let snapshot = resource_storage::masterFile(out_dir, &master_sha256, false);
    if let Some(parent) = snapshot.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    if !snapshot.exists() {
        writeAtomic(&snapshot, &master_bytes)?;
    } else {
        ensure!(
            sha256_hex(&fs::read(&snapshot)?) == master_sha256,
            "immutable master snapshot changed"
        );
    }
    let connection = Connection::open_with_flags(&snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let compressed_master = resource_storage::masterFile(out_dir, &master_sha256, true);
    if !compressed_master.exists() {
        writeAtomic(&compressed_master, &gzip(&master_bytes)?)?;
    }

    let early_input = early_connection
        .as_ref()
        .zip(early_master.as_ref().map(|early| &early.meta));
    let generated = generators::generate_all(
        &connection,
        jp_connection.as_ref(),
        jp_names_connection.as_ref(),
        early_input,
        &marker,
    )?;
    let artifacts = write_outputs(
        generated.public,
        out_dir,
        &version_dir,
        &version,
        GLOBAL_RESOURCE_PATH,
        write_json,
    )?;
    enforce_named_budget(
        &artifacts,
        "banner_timeline.json",
        PUBLIC_TIMELINE_GZIP_BUDGET,
    )?;

    let generated_at = Utc::now();
    let mut preliminary_snapshot_info: Option<(PathBuf, String, PreliminaryMasterInfo)> = None;
    if let Some(early) = &early_master {
        let early_bytes = fs::read(&early.path)
            .with_context(|| format!("failed to read early master at {}", early.path.display()))?;
        let early_sha256 = sha256_hex(&early_bytes);
        let early_snapshot = resource_storage::masterFile(out_dir, &early_sha256, false);
        if !early_snapshot.exists() {
            writeAtomic(&early_snapshot, &early_bytes)?;
        }
        let compressed_early = resource_storage::masterFile(out_dir, &early_sha256, true);
        if !compressed_early.exists() {
            writeAtomic(&compressed_early, &gzip(&early_bytes)?)?;
        }
        let info = PreliminaryMasterInfo {
            marker: format!("preliminary:{}", early.meta.resource_version),
            resource_version: early.meta.resource_version.clone(),
            live_resource_version: early.meta.live_resource_version.clone(),
            detected_at: early.meta.detected_at.clone(),
            cdn_last_modified: early.meta.last_modified.clone(),
            short_hash: early_sha256[..master_history::SHORT_HASH_LENGTH].to_string(),
            sha256: early_sha256.clone(),
            path: format!("/resources/masterdata/preliminary/{version}/master.mdb.gz"),
            current_path: "/resources/masterdata/preliminary/master.mdb.gz".to_string(),
            bytes: early_bytes.len() as u64,
        };
        preliminary_snapshot_info = Some((early_snapshot, early_sha256, info));
    }

    let manifest = ResourceManifest {
        version: version.clone(),
        generated_at: generated_at.to_rfc3339(),
        base_path: format!("{GLOBAL_RESOURCE_PATH}/{version}"),
        master: MasterInfo {
            marker,
            sha256: master_sha256,
            path: Some(format!("/resources/simulator/{version}/master.mdb.gz")),
            bytes: Some(master_bytes.len() as u64),
        },
        preliminary_master: preliminary_snapshot_info
            .as_ref()
            .map(|(_, _, info)| info.clone()),
        inputs,
        artifacts,
    };

    fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create {}", out_dir.display()))?;
    let manifest_json = serde_json::to_vec_pretty(&manifest)?;
    writeAtomic(&version_dir.join("manifest.json"), &manifest_json)
        .with_context(|| format!("failed to write manifest in {}", version_dir.display()))?;
    writeAtomic(&out_dir.join("manifest.json"), &manifest_json)
        .with_context(|| format!("failed to write manifest in {}", out_dir.display()))?;
    let current_master = MasterSnapshot {
        sha256: &manifest.master.sha256,
        path: &snapshot,
    };
    let live_resource_version = crate::master_fetch::localResourceVersion(master_path);
    let release_date = generated_at.format("%Y-%m-%d").to_string();
    recordMasterRelease(
        out_dir,
        &current_master,
        previous_manifest.as_ref(),
        &release_date,
        live_resource_version.as_deref(),
    );
    if let Some(live_version) = live_resource_version.as_deref() {
        if let Err(error) = master_history::markPromotedPreliminaryVersions(
            out_dir,
            live_version,
            &manifest.generated_at,
        ) {
            warn!(error = %error, "failed to update promoted preliminary resource versions");
        }
    }
    if let (Some(early), Some((early_snapshot_path, early_sha256, _))) =
        (&early_master, &preliminary_snapshot_info)
    {
        let master_changed = early_sha256 != &manifest.master.sha256;
        if let Err(error) = master_history::recordPreliminaryVersion(
            out_dir,
            &early.meta,
            early_sha256,
            master_changed,
        ) {
            warn!(error = %error, "failed to record preliminary CDN resource version");
        }
        if master_changed {
            let early_snapshot = MasterSnapshot {
                sha256: early_sha256,
                path: early_snapshot_path,
            };
            if let Err(error) = master_history::recordPreliminaryRelease(
                out_dir,
                &early_snapshot,
                &current_master,
                &early.meta,
                &release_date,
            ) {
                warn!(error = %error, "failed to record preliminary master release history");
            }
        }
    }

    let planner_root = out_dir.join("planner");
    let planner_version_dir = planner_root.join(&version);
    fs::create_dir_all(&planner_version_dir)
        .with_context(|| format!("failed to create {}", planner_version_dir.display()))?;
    let planner_artifacts = write_outputs(
        generated.planner,
        out_dir,
        &planner_version_dir,
        &version,
        "/resources/planner",
        write_json,
    )?;
    enforce_planner_budgets(&planner_artifacts)?;
    let planner_manifest = ResourceManifest {
        version: version.clone(),
        generated_at: manifest.generated_at.clone(),
        base_path: format!("/resources/planner/{}", version),
        master: manifest.master.clone(),
        preliminary_master: manifest.preliminary_master.clone(),
        inputs: manifest.inputs.clone(),
        artifacts: planner_artifacts,
    };
    let planner_manifest_json = serde_json::to_vec_pretty(&planner_manifest)?;
    let planner_manifest_gzip = gzip(&planner_manifest_json)?;
    if planner_manifest_gzip.len() > PLANNER_MANIFEST_GZIP_BUDGET {
        anyhow::bail!(
            "planner manifest exceeds gzip budget: {} > {} bytes",
            planner_manifest_gzip.len(),
            PLANNER_MANIFEST_GZIP_BUDGET
        );
    }
    fs::write(
        planner_version_dir.join("manifest.json"),
        &planner_manifest_json,
    )
    .with_context(|| {
        format!(
            "failed to write planner manifest in {}",
            planner_version_dir.display()
        )
    })?;
    fs::write(planner_root.join("manifest.json"), planner_manifest_json).with_context(|| {
        format!(
            "failed to write planner manifest in {}",
            planner_root.display()
        )
    })?;
    resource_storage::pruneVersions(out_dir, &[out_dir, &planner_root]);

    Ok(manifest)
}

/// Where the JP set is written: a data directory of its own inside the Global one.
pub fn jp_data_dir(out_dir: &Path) -> PathBuf {
    out_dir.join(JP_DATA_FOLDER)
}

/// Generates the JP set from the JP master into `jp/` of the data directory, apart from the
/// Global export and with a manifest of its own. The Global master only says which JP cards
/// Global has released.
pub fn generate_jp_resources(
    jp_master_path: &Path,
    global_master_path: &Path,
    out_dir: &Path,
    write_json: bool,
) -> Result<ResourceManifest> {
    store::requireLoaded()?;
    let _generation = lockGeneration()?;
    let master_bytes = fs::read(jp_master_path)
        .with_context(|| format!("failed to read JP master at {}", jp_master_path.display()))?;
    let master_sha256 = sha256_hex(&master_bytes);
    let marker = read_master_marker(jp_master_path)
        .unwrap_or_else(|| format!("master-{}", &master_sha256[..12]));
    let (version, inputs) = jp_set_version(&marker, &master_sha256, global_master_path)?;

    let jp = Connection::open_with_flags(jp_master_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open JP master at {}", jp_master_path.display()))?;
    let global = Connection::open_with_flags(global_master_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| {
            format!(
                "failed to open Global master at {}",
                global_master_path.display()
            )
        })?;
    let outputs = generators::generate_jp(&jp, &global, &marker)?;

    // Served at `<base_path>/master.mdb.gz`, for consumers that need more than the resources.
    // The same `masters/` store as Global's, shared when both regions run the same master.
    let compressed_master = resource_storage::masterFile(out_dir, &master_sha256, true);
    if !compressed_master.exists() {
        if let Some(parent) = compressed_master.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        writeAtomic(&compressed_master, &gzip(&master_bytes)?)?;
    }

    let jp_dir = jp_data_dir(out_dir);
    let version_dir = jp_dir.join(&version);
    fs::create_dir_all(&version_dir)
        .with_context(|| format!("failed to create {}", version_dir.display()))?;
    let artifacts = write_outputs(
        outputs,
        out_dir,
        &version_dir,
        &version,
        JP_RESOURCE_PATH,
        write_json,
    )?;

    let manifest = ResourceManifest {
        version: version.clone(),
        generated_at: Utc::now().to_rfc3339(),
        base_path: format!("{JP_RESOURCE_PATH}/{version}"),
        master: MasterInfo {
            marker,
            sha256: master_sha256,
            path: Some(format!("{JP_RESOURCE_PATH}/{version}/{JP_MASTER_FILE}")),
            bytes: Some(master_bytes.len() as u64),
        },
        preliminary_master: None,
        inputs,
        artifacts,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest)?;
    writeAtomic(&version_dir.join("manifest.json"), &manifest_json)
        .with_context(|| format!("failed to write manifest in {}", version_dir.display()))?;
    writeAtomic(&jp_dir.join("manifest.json"), &manifest_json)
        .with_context(|| format!("failed to write manifest in {}", jp_dir.display()))?;
    resource_storage::pruneVersions(out_dir, &[&jp_dir]);

    Ok(manifest)
}

/// The version the JP set would have for these two masters, to tell whether the set on disk is
/// current without generating it.
pub fn jp_resources_version(jp_master_path: &Path, global_master_path: &Path) -> Result<String> {
    store::requireLoaded()?;
    let master_sha256 =
        sha256_hex(&fs::read(jp_master_path).with_context(|| {
            format!("failed to read JP master at {}", jp_master_path.display())
        })?);
    let marker = read_master_marker(jp_master_path)
        .unwrap_or_else(|| format!("master-{}", &master_sha256[..12]));
    let (version, _) = jp_set_version(&marker, &master_sha256, global_master_path)?;
    Ok(version)
}

/// Release flags and English names come from the Global master and the bundled names, so an
/// update to either changes the JP set too.
fn jp_set_version(
    marker: &str,
    master_sha256: &str,
    global_master_path: &Path,
) -> Result<(String, BTreeMap<String, String>)> {
    let global_sha256 = sha256_hex(&fs::read(global_master_path).with_context(|| {
        format!(
            "failed to read Global master at {}",
            global_master_path.display()
        )
    })?);
    let mut names = Sha256::new();
    crate::jp_names::hashNames(&mut names);
    let inputs = BTreeMap::from([
        ("master".to_string(), master_sha256.to_string()),
        ("global".to_string(), global_sha256),
        ("names".to_string(), hex::encode(names.finalize())),
        ("format".to_string(), JP_SET_FORMAT.to_string()),
    ]);
    Ok((versionName(marker, &inputs), inputs))
}

/// Stores each output in the data directory's blobs; only the opt-in plain JSON goes into the
/// version folder.
fn write_outputs(
    outputs: Vec<generators::ResourceOutput>,
    data_dir: &Path,
    version_dir: &Path,
    version: &str,
    route_prefix: &str,
    write_json: bool,
) -> Result<Vec<ResourceArtifact>> {
    let mut artifacts = Vec::with_capacity(outputs.len());
    for output in outputs {
        let json_bytes = serde_json::to_vec(&output.value)?;
        let json_sha256 = sha256_hex(&json_bytes);
        let gzip_bytes = gzip(&json_bytes)?;
        resource_storage::writeBlob(data_dir, &json_sha256, &gzip_bytes)?;
        if write_json {
            let json_path = version_dir.join(&output.file_name);
            writeAtomic(&json_path, &json_bytes)
                .with_context(|| format!("failed to write {}", json_path.display()))?;
        }
        artifacts.push(ResourceArtifact {
            name: output.file_name.clone(),
            path: format!("{route_prefix}/{version}/{}.gz", output.file_name),
            current_path: format!("{route_prefix}/current/{}.gz", output.file_name),
            content_type: "application/json; charset=utf-8".to_string(),
            content_encoding: "gzip".to_string(),
            etag: format!("\"sha256-{}\"", json_sha256),
            sha256: json_sha256,
            json_bytes: json_bytes.len() as u64,
            gzip_bytes: gzip_bytes.len() as u64,
        });
    }
    Ok(artifacts)
}

/// The history is supplementary, so a failure is logged instead of blocking the export.
#[allow(non_snake_case)]
fn recordMasterRelease(
    out_dir: &Path,
    current: &MasterSnapshot,
    previous_manifest: Option<&ResourceManifest>,
    date: &str,
    resource_version: Option<&str>,
) {
    let previous_path = previous_manifest.map(|manifest| {
        resource_storage::masterPath(out_dir, &manifest.version, &manifest.master.sha256, false)
    });
    let previous = previous_manifest
        .zip(previous_path.as_deref())
        .map(|(manifest, path)| MasterSnapshot {
            sha256: &manifest.master.sha256,
            path,
        });
    if let Err(error) =
        master_history::recordRelease(out_dir, current, previous.as_ref(), date, resource_version)
    {
        warn!(error = %error, "failed to record the master release history");
    }
}

/// Held while a resource set is generated, and by whatever replaces data generation reads, so
/// one export never mixes two versions of it.
#[allow(non_snake_case)]
pub(crate) fn lockGeneration() -> Result<std::sync::MutexGuard<'static, ()>> {
    GENERATION_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("resource generation lock poisoned"))
}

#[allow(non_snake_case)]
pub(crate) fn writeAtomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension("next");
    fs::write(&temporary, bytes)?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn enforce_named_budget(artifacts: &[ResourceArtifact], name: &str, budget: u64) -> Result<()> {
    let artifact = artifacts
        .iter()
        .find(|artifact| artifact.name == name)
        .with_context(|| format!("required generated resource {name} is missing"))?;
    if artifact.gzip_bytes > budget {
        anyhow::bail!(
            "{} exceeds gzip budget: {} > {} bytes",
            name,
            artifact.gzip_bytes,
            budget
        );
    }
    Ok(())
}

fn enforce_planner_budgets(artifacts: &[ResourceArtifact]) -> Result<()> {
    let initial_bytes = artifacts
        .iter()
        .filter(|artifact| {
            matches!(
                artifact.name.as_str(),
                "planner_core.json" | "planner_income.json" | "planner_rewards.json"
            )
        })
        .map(|artifact| artifact.gzip_bytes)
        .sum::<u64>();
    if initial_bytes > PLANNER_INITIAL_GZIP_BUDGET {
        anyhow::bail!(
            "initial planner payload exceeds gzip budget: {} > {} bytes",
            initial_bytes,
            PLANNER_INITIAL_GZIP_BUDGET
        );
    }
    for artifact in artifacts
        .iter()
        .filter(|artifact| artifact.name.starts_with("planner_gacha_"))
    {
        if artifact.gzip_bytes > PLANNER_GACHA_SHARD_GZIP_BUDGET {
            anyhow::bail!(
                "{} exceeds gzip budget: {} > {} bytes",
                artifact.name,
                artifact.gzip_bytes,
                PLANNER_GACHA_SHARD_GZIP_BUDGET
            );
        }
    }
    Ok(())
}

pub fn read_manifest(data_dir: &Path) -> Result<ResourceManifest> {
    let manifest_path = data_dir.join("manifest.json");
    read_manifest_path(&manifest_path)
}

pub fn read_version_manifest(data_dir: &Path, version: &str) -> Result<ResourceManifest> {
    let manifest_path = data_dir.join(version).join("manifest.json");
    read_manifest_path(&manifest_path)
}

fn read_manifest_path(manifest_path: &Path) -> Result<ResourceManifest> {
    let manifest_json = fs::read(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    Ok(serde_json::from_slice(&manifest_json)?)
}

fn read_master_marker(master_path: &Path) -> Option<String> {
    let marker_path = marker_path(master_path);
    fs::read_to_string(marker_path)
        .ok()
        .map(|marker| marker.trim().to_string())
        .filter(|marker| !marker.is_empty())
}

fn marker_path(master_path: &Path) -> PathBuf {
    let mut marker_path = OsString::from(master_path.as_os_str());
    marker_path.push(".version");
    PathBuf::from(marker_path)
}

fn sanitize_version(version: &str) -> String {
    version
        .chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => character,
            _ => '-',
        })
        .collect()
}

pub(crate) fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::{
        enforce_named_budget, enforce_planner_budgets, ResourceArtifact,
        PLANNER_GACHA_SHARD_GZIP_BUDGET, PLANNER_INITIAL_GZIP_BUDGET, PUBLIC_TIMELINE_GZIP_BUDGET,
    };

    fn artifact(name: &str, gzip_bytes: u64) -> ResourceArtifact {
        ResourceArtifact {
            name: name.to_string(),
            path: String::new(),
            current_path: String::new(),
            content_type: "application/json".to_string(),
            content_encoding: "gzip".to_string(),
            etag: String::new(),
            sha256: String::new(),
            json_bytes: gzip_bytes,
            gzip_bytes,
        }
    }

    /// The Global master in the repository root stands in for both masters: the queries and the
    /// layout are what is checked, and every card of a master is released where that master is
    /// from.
    #[test]
    fn jp_set_is_written_apart_with_its_own_manifest() {
        crate::store::requireStoreData!();
        use super::{generate_jp_resources, jp_data_dir, jp_resources_version, read_manifest};

        let master = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("master.mdb");
        if !master.is_file() {
            eprintln!("skipped: no master.mdb in the repository root; `fetch-master` downloads it");
            return;
        }
        let out = std::env::temp_dir().join(format!("jp-resource-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);

        let manifest = generate_jp_resources(&master, &master, &out, false).unwrap();

        assert_eq!(
            manifest.base_path,
            format!("/resources/jp/{}", manifest.version)
        );
        assert_eq!(
            manifest.version,
            jp_resources_version(&master, &master).unwrap()
        );
        assert!(!out.join("manifest.json").exists());
        let jp_dir = jp_data_dir(&out);
        assert_eq!(read_manifest(&jp_dir).unwrap().version, manifest.version);

        let names: Vec<&str> = manifest
            .artifacts
            .iter()
            .map(|artifact| artifact.name.as_str())
            .collect();
        assert!(names.contains(&"character.json") && names.contains(&"skills.json"));
        assert!(names.contains(&"simulator_skills.json"));
        assert_eq!(
            manifest.master.path.as_deref(),
            Some(format!("/resources/jp/{}/master.mdb.gz", manifest.version).as_str())
        );
        assert!(crate::resource_storage::masterFile(&out, &manifest.master.sha256, true).is_file());
        // Built around Global's schedule; a JP set has neither.
        assert!(!names.contains(&"banner_timeline.json"));
        assert!(!names.iter().any(|name| name.starts_with("planner_")));
        for artifact in &manifest.artifacts {
            assert_eq!(
                artifact.current_path,
                format!("/resources/jp/current/{}.gz", artifact.name)
            );
            assert!(crate::resource_storage::blobFile(&out, &artifact.sha256).is_file());
        }

        let character = manifest
            .artifacts
            .iter()
            .find(|artifact| artifact.name == "character.json")
            .unwrap();
        let gzipped = std::fs::read(crate::resource_storage::blobFile(&out, &character.sha256));
        let mut json = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(gzipped.unwrap().as_slice()),
            &mut json,
        )
        .unwrap();
        let characters: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let characters = characters.as_array().unwrap();
        assert!(!characters.is_empty());
        assert!(characters
            .iter()
            .all(|card| card["isReleased_jp"] == true && card["isReleased_en"] == true));

        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    #[allow(non_snake_case)]
    fn versionsSharingAnArtifactStoreItOnce() {
        use super::write_outputs;
        use crate::generators::ResourceOutput;

        let out = std::env::temp_dir().join(format!("shared-blobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let outputs = |skills: i32| {
            vec![
                ResourceOutput {
                    file_name: "factors.json".into(),
                    value: serde_json::json!([1, 2, 3]),
                },
                ResourceOutput {
                    file_name: "skills.json".into(),
                    value: serde_json::json!([skills]),
                },
            ]
        };

        let mut versions = Vec::new();
        for (version, skills) in [("v1", 1), ("v2", 2)] {
            let version_dir = out.join(version);
            std::fs::create_dir_all(&version_dir).unwrap();
            versions.push(
                write_outputs(outputs(skills), &out, &version_dir, version, "/r", false).unwrap(),
            );
        }

        assert_eq!(versions[0][0].sha256, versions[1][0].sha256);
        assert_eq!(versions[1][0].path, "/r/v2/factors.json.gz");
        assert_ne!(versions[0][1].sha256, versions[1][1].sha256);
        assert_eq!(std::fs::read_dir(out.join("blobs")).unwrap().count(), 3);
        for version in ["v1", "v2"] {
            assert_eq!(std::fs::read_dir(out.join(version)).unwrap().count(), 0);
        }
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    #[allow(non_snake_case)]
    fn everyInputNamesItsOwnVersion() {
        use super::versionName;
        use std::collections::BTreeMap;

        let inputs = BTreeMap::from([
            ("master".to_string(), "a".repeat(64)),
            ("timeline".to_string(), "b".repeat(64)),
        ]);
        let version = versionName("1.35.5:10008790", &inputs);
        assert!(version.starts_with("1.35.5-10008790-"));
        assert_eq!(version, "1.35.5-10008790-964879571c51");
        assert_eq!(version, versionName("1.35.5:10008790", &inputs.clone()));

        let mut changed = inputs.clone();
        changed.insert("timeline".to_string(), "c".repeat(64));
        assert_ne!(versionName("1.35.5:10008790", &changed), version);
        // The same hash under another input's name is another version too.
        let renamed = BTreeMap::from([
            ("master".to_string(), "a".repeat(64)),
            ("planner".to_string(), "b".repeat(64)),
        ]);
        assert_ne!(versionName("1.35.5:10008790", &renamed), version);
    }

    #[test]
    fn rejects_timeline_over_public_budget() {
        let artifacts = vec![artifact(
            "banner_timeline.json",
            PUBLIC_TIMELINE_GZIP_BUDGET + 1,
        )];
        assert!(enforce_named_budget(
            &artifacts,
            "banner_timeline.json",
            PUBLIC_TIMELINE_GZIP_BUDGET
        )
        .is_err());
    }

    #[test]
    fn rejects_oversized_initial_planner_payload() {
        let artifacts = vec![artifact(
            "planner_core.json",
            PLANNER_INITIAL_GZIP_BUDGET + 1,
        )];
        assert!(enforce_planner_budgets(&artifacts).is_err());
    }

    #[test]
    fn rejects_oversized_gacha_shard() {
        let artifacts = vec![artifact(
            "planner_gacha_2026.json",
            PLANNER_GACHA_SHARD_GZIP_BUDGET + 1,
        )];
        assert!(enforce_planner_budgets(&artifacts).is_err());
    }
}
