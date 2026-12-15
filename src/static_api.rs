use crate::master_history::{self, sqliteValueToJson};
use crate::pipeline::{
    jp_data_dir, read_manifest, read_version_manifest, ResourceManifest, JP_MASTER_FILE,
};
use crate::resource_storage;
use anyhow::{Context, Result};
use axum::extract::{Path, Query, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
    IF_NONE_MATCH, ORIGIN, REFERER, VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use tokio::fs;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::info;

const MAX_SQL_ROWS: usize = 1_000;
const MAX_SQL_LENGTH: usize = 16_384;

#[derive(Clone)]
pub(crate) struct AppState {
    data_dir: PathBuf,
    master_path: PathBuf,
    protected: bool,
}

pub async fn serve(data_dir: PathBuf, master_path: PathBuf, bind: SocketAddr) -> Result<()> {
    let state = AppState {
        data_dir,
        master_path,
        protected: false,
    };

    if let Some(internal_port) = internal_resources_port() {
        let internal_host =
            std::env::var("RESOURCES_INTERNAL_HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let internal_bind = format!("{}:{}", internal_host, internal_port)
            .parse::<SocketAddr>()
            .context("failed to parse RESOURCES_INTERNAL_HOST/RESOURCES_INTERNAL_PORT")?;
        let internal_app = resource_router(state.clone(), false);
        tokio::spawn(async move {
            match tokio::net::TcpListener::bind(internal_bind).await {
                Ok(listener) => {
                    info!(address = %internal_bind, "serving internal generated resources");
                    if let Err(error) = axum::serve(listener, internal_app).await {
                        tracing::error!("internal resources server stopped: {}", error);
                    }
                }
                Err(error) => {
                    tracing::error!("failed to bind internal resources server: {}", error)
                }
            }
        });
    }

    let app = resource_router(state, true);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(address = %bind, "serving generated resources");
    axum::serve(listener, app).await?;
    Ok(())
}

fn resource_router(mut state: AppState, protected: bool) -> Router {
    let mut public_state = state.clone();
    public_state.protected = false;
    let public = Router::new()
        .route("/health", get(healthz))
        .route("/healthz", get(healthz))
        .route("/resources", get(get_manifest))
        .route("/resources/", get(get_manifest))
        .route("/resources/healthz", get(healthz))
        .route("/resources/en/manifest.json", get(get_manifest))
        .route(
            "/resources/en/current/:file_name",
            get(get_current_resource),
        )
        .route(
            "/resources/en/:version/:file_name",
            get(get_versioned_resource),
        )
        // Clients from before the region split read the Global set here.
        .route("/resources/manifest.json", get(get_manifest))
        .route("/resources/current/:file_name", get(get_current_resource))
        .route(
            "/resources/:version/:file_name",
            get(get_versioned_resource),
        )
        .route("/resources/jp/manifest.json", get(get_jp_manifest))
        .route(
            "/resources/jp/current/:file_name",
            get(get_current_jp_resource),
        )
        .route(
            "/resources/jp/:version/:file_name",
            get(get_versioned_jp_resource),
        )
        .route(
            "/resources/masterdata/versions.json",
            get(getMasterVersions),
        )
        .route(
            "/resources/masterdata/preliminary-versions.json",
            get(getPreliminaryVersions),
        )
        .route("/resources/masterdata/diffs/:file_name", get(getMasterDiff))
        .route(
            "/resources/masterdata/preliminary/master.mdb.gz",
            get(getCurrentPreliminaryMaster),
        )
        .route(
            "/resources/masterdata/preliminary/:version/master.mdb.gz",
            get(getPreliminaryVersionMaster),
        )
        .route(
            "/resources/simulator/:version/master.mdb.gz",
            get(getSimulatorMaster),
        )
        .with_state(public_state);

    state.protected = protected;
    let sql = Router::new().route("/resources/current/sql", get(get_current_sql));
    let sql = if protected {
        sql.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::browser_proof::api_protection_middleware,
        ))
    } else {
        sql
    };
    let sql = sql.with_state(state.clone());

    let planner = Router::new()
        .route(
            "/resources/planner/manifest.json",
            get(get_planner_manifest),
        )
        .route(
            "/resources/planner/current/:file_name",
            get(get_current_planner_resource),
        )
        .route(
            "/resources/planner/:version/:file_name",
            get(get_versioned_planner_resource),
        );
    let planner = if protected {
        planner.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::browser_proof::planner_protection_middleware,
        ))
    } else {
        planner
    };
    let planner = planner.with_state(state);

    public
        .merge(sql)
        .merge(planner)
        .layer(cors_layer())
        .layer(TraceLayer::new_for_http())
}

fn internal_resources_port() -> Option<u16> {
    std::env::var("RESOURCES_INTERNAL_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
}

fn cors_layer() -> CorsLayer {
    let origins: Vec<HeaderValue> = allowed_origins()
        .into_iter()
        .filter_map(|origin| origin.parse().ok())
        .collect();

    CorsLayer::new()
        .allow_origin(origins)
        .allow_credentials(true)
        .allow_methods([Method::GET, Method::HEAD, Method::OPTIONS])
        .allow_headers([
            CONTENT_TYPE,
            AUTHORIZATION,
            ACCEPT,
            REFERER,
            ORIGIN,
            "X-Browser-Proof".parse().unwrap(),
            "X-Browser-Proof-Source".parse().unwrap(),
            "X-API-Key".parse().unwrap(),
            "X-API-Token".parse().unwrap(),
        ])
        .expose_headers([
            "Set-Cookie".parse().unwrap(),
            "X-Browser-Proof".parse().unwrap(),
            "X-Browser-Proof-TTL".parse().unwrap(),
            "X-Browser-Proof-Source".parse().unwrap(),
        ])
}

fn allowed_origins() -> Vec<String> {
    std::env::var("ALLOWED_ORIGINS")
        .unwrap_or_else(|_| {
            if std::env::var("DEBUG_MODE").unwrap_or_default() == "true" {
                "http://localhost:4200,http://localhost:3000,http://127.0.0.1:4200".to_string()
            } else {
                "https://uma.moe,https://www.uma.moe,https://beta.uma.moe,https://honse.moe,https://www.honse.moe".to_string()
            }
        })
        .split(',')
        .map(|origin| origin.trim().to_string())
        .filter(|origin| !origin.is_empty())
        .collect()
}

async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

async fn get_manifest(
    State(state): State<AppState>,
    request: HeaderMap,
) -> Result<Response, ApiError> {
    manifest_response(&state.data_dir.join("manifest.json"), &request).await
}

/// The JP set's manifest. The set is public like the Global one and served the same way.
async fn get_jp_manifest(
    State(state): State<AppState>,
    request: HeaderMap,
) -> Result<Response, ApiError> {
    manifest_response(
        &jp_data_dir(&state.data_dir).join("manifest.json"),
        &request,
    )
    .await
}

async fn manifest_response(
    manifest_path: &FsPath,
    request: &HeaderMap,
) -> Result<Response, ApiError> {
    let manifest_bytes = fs::read(manifest_path).await.map_err(|error| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("failed to read {}: {}", manifest_path.display(), error),
        )
    })?;

    let mut headers = HeaderMap::new();
    let etag = format!("\"sha256-{:x}\"", Sha256::digest(&manifest_bytes));
    headers.insert(ETAG, header_value(&etag)?);
    if request
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(&etag)
    {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(manifest_cache_control(false)),
    );
    headers.insert(VARY, HeaderValue::from_static(protected_vary_header(false)));
    headers.insert(CONTENT_LENGTH, header_value(manifest_bytes.len())?);
    Ok((headers, manifest_bytes).into_response())
}

/// Rejects path segments that could escape a versioned set folder or read its mutable manifest.
fn validate_resource_version(version: &str) -> Result<(), ApiError> {
    if version.is_empty()
        || version.len() > 240
        || matches!(version, "." | "..")
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid resource version",
        ));
    }
    Ok(())
}

/// Serves the exact database each export was generated from, for the simulator and the
/// frontend's Master Data browser. Versioned paths never change, so CDNs may keep them.
#[allow(non_snake_case)]
async fn getSimulatorMaster(
    State(state): State<AppState>,
    Path(version): Path<String>,
) -> Result<Response, ApiError> {
    validate_resource_version(&version)?;

    let manifest = read_version_manifest(&state.data_dir, &version).map_err(internal_error)?;
    let path =
        resource_storage::masterPath(&state.data_dir, &version, &manifest.master.sha256, true);
    master_response(&path, &manifest.master.sha256, true).await
}

/// The gzipped master at `path` as a SQLite download, tagged with its hash.
async fn master_response(
    path: &FsPath,
    sha256: &str,
    immutable: bool,
) -> Result<Response, ApiError> {
    let bytes = fs::read(path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ApiError::new(StatusCode::NOT_FOUND, "master not stored for this version")
        } else {
            internal_error(error)
        }
    })?;
    let headers = [
        (
            CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.sqlite3"),
        ),
        (CONTENT_ENCODING, HeaderValue::from_static("gzip")),
        (
            CACHE_CONTROL,
            HeaderValue::from_static(resource_cache_control(false, immutable)),
        ),
        (ETAG, header_value(format!("\"sha256-{sha256}\""))?),
    ];
    Ok((headers, bytes).into_response())
}

/// Serves the unreleased early Global CDN database for the frontend Master Data browser when one
/// is staged ahead of live. Versioned paths are immutable and CDN-cacheable.
#[allow(non_snake_case)]
async fn getPreliminaryVersionMaster(
    State(state): State<AppState>,
    Path(version): Path<String>,
) -> Result<Response, ApiError> {
    validate_resource_version(&version)?;

    let manifest = read_version_manifest(&state.data_dir, &version).map_err(internal_error)?;
    let preliminary = manifest.preliminary_master.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "no preliminary master is available for this version",
        )
    })?;
    serveMasterSnapshot(&state.data_dir, &version, &preliminary.sha256, true).await
}

/// Serves the currently active unreleased early Global CDN database, or 404 when none is staged.
#[allow(non_snake_case)]
async fn getCurrentPreliminaryMaster(State(state): State<AppState>) -> Result<Response, ApiError> {
    let manifest = read_manifest(&state.data_dir).map_err(internal_error)?;
    let preliminary = manifest.preliminary_master.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "no preliminary master is currently available",
        )
    })?;
    serveMasterSnapshot(
        &state.data_dir,
        &manifest.version,
        &preliminary.sha256,
        false,
    )
    .await
}

#[allow(non_snake_case)]
async fn serveMasterSnapshot(
    data_dir: &FsPath,
    version: &str,
    sha256: &str,
    immutable: bool,
) -> Result<Response, ApiError> {
    let path = resource_storage::masterPath(data_dir, version, sha256, true);
    master_response(&path, sha256, immutable).await
}

/// Tracks every unreleased Global CDN resource version observed ahead of live, oldest first.
#[allow(non_snake_case)]
async fn getPreliminaryVersions(State(state): State<AppState>) -> Result<Response, ApiError> {
    let path = master_history::preliminaryVersionsPath(&state.data_dir);
    let bytes = match fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => b"[]".to_vec(),
        Err(error) => {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to read {}: {}", path.display(), error),
            ));
        }
    };

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(resource_cache_control(false, false)),
    );
    headers.insert(VARY, HeaderValue::from_static(resource_vary_header(false)));
    headers.insert(CONTENT_LENGTH, header_value(bytes.len())?);
    Ok((headers, bytes).into_response())
}

/// The release list grows with each master, so it uses the short mutable-resource cache.
#[allow(non_snake_case)]
async fn getMasterVersions(State(state): State<AppState>) -> Result<Response, ApiError> {
    let path = master_history::versionsPath(&state.data_dir);
    let bytes = fs::read(&path).await.map_err(|error| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("failed to read {}: {}", path.display(), error),
        )
    })?;

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(resource_cache_control(false, false)),
    );
    headers.insert(VARY, HeaderValue::from_static(resource_vary_header(false)));
    headers.insert(CONTENT_LENGTH, header_value(bytes.len())?);
    Ok((headers, bytes).into_response())
}

/// A release's diff never changes once written, so it is cached like versioned resources.
#[allow(non_snake_case)]
async fn getMasterDiff(
    State(state): State<AppState>,
    Path(file_name): Path<String>,
) -> Result<Response, ApiError> {
    let short_hash = file_name
        .strip_suffix(".json.gz")
        .filter(|short_hash| master_history::isShortHash(short_hash))
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid master diff name"))?;
    let path = master_history::diffPath(&state.data_dir, short_hash);
    let bytes = fs::read(&path).await.map_err(|error| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("failed to read {}: {}", path.display(), error),
        )
    })?;

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(resource_cache_control(false, true)),
    );
    headers.insert(VARY, HeaderValue::from_static(resource_vary_header(false)));
    headers.insert(CONTENT_LENGTH, header_value(bytes.len())?);
    Ok((headers, bytes).into_response())
}

async fn get_current_resource(
    State(state): State<AppState>,
    Path(file_name): Path<String>,
) -> Result<Response, ApiError> {
    let manifest = read_manifest(&state.data_dir).map_err(internal_error)?;
    resource_response(
        &state.data_dir,
        &state.data_dir,
        &manifest,
        &manifest.version,
        &file_name,
        false,
        false,
        true,
    )
    .await
}

async fn get_current_jp_resource(
    State(state): State<AppState>,
    Path(file_name): Path<String>,
) -> Result<Response, ApiError> {
    let jp_dir = jp_data_dir(&state.data_dir);
    let manifest = read_manifest(&jp_dir).map_err(internal_error)?;
    if file_name == JP_MASTER_FILE {
        return jp_master_response(&state.data_dir, &manifest, false).await;
    }
    resource_response(
        &state.data_dir,
        &jp_dir,
        &manifest,
        &manifest.version,
        &file_name,
        false,
        false,
        true,
    )
    .await
}

async fn get_versioned_jp_resource(
    State(state): State<AppState>,
    Path((version, file_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    validate_resource_version(&version)?;
    let jp_dir = jp_data_dir(&state.data_dir);
    let current_manifest = read_manifest(&jp_dir).map_err(internal_error)?;
    let manifest = if version == current_manifest.version {
        current_manifest
    } else {
        read_version_manifest(&jp_dir, &version).map_err(internal_error)?
    };
    if file_name == JP_MASTER_FILE {
        return jp_master_response(&state.data_dir, &manifest, true).await;
    }
    resource_response(
        &state.data_dir,
        &jp_dir,
        &manifest,
        &version,
        &file_name,
        true,
        false,
        true,
    )
    .await
}

/// The JP master a JP set was generated from. Only `masters/` holds it: sets generated before
/// it was stored get a 404.
async fn jp_master_response(
    data_dir: &FsPath,
    manifest: &ResourceManifest,
    immutable: bool,
) -> Result<Response, ApiError> {
    if !resource_storage::isSha256(&manifest.master.sha256) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "master not stored for this version",
        ));
    }
    let path = resource_storage::masterFile(data_dir, &manifest.master.sha256, true);
    master_response(&path, &manifest.master.sha256, immutable).await
}

async fn get_planner_manifest(State(state): State<AppState>) -> Result<Response, ApiError> {
    let manifest_path = state.data_dir.join("planner").join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path).await.map_err(|error| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("failed to read {}: {}", manifest_path.display(), error),
        )
    })?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(manifest_cache_control(state.protected)),
    );
    headers.insert(
        VARY,
        HeaderValue::from_static(protected_vary_header(state.protected)),
    );
    headers.insert(CONTENT_LENGTH, header_value(manifest_bytes.len())?);
    Ok((headers, manifest_bytes).into_response())
}

async fn get_current_planner_resource(
    State(state): State<AppState>,
    Path(file_name): Path<String>,
) -> Result<Response, ApiError> {
    let planner_dir = state.data_dir.join("planner");
    let manifest = read_manifest(&planner_dir).map_err(internal_error)?;
    resource_response(
        &state.data_dir,
        &planner_dir,
        &manifest,
        &manifest.version,
        &file_name,
        false,
        state.protected,
        false,
    )
    .await
}

#[derive(Deserialize)]
struct SqlQueryRequest {
    sql: String,
    #[serde(default)]
    master: Option<String>,
}

#[derive(Serialize)]
struct SqlQueryResponse {
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
    truncated: bool,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
}

async fn get_current_sql(
    State(state): State<AppState>,
    Query(query): Query<SqlQueryRequest>,
) -> Result<Response, ApiError> {
    validate_read_only_sql(&query.sql)?;

    let master_path = match query.master.as_deref() {
        None | Some("") | Some("live") => state.master_path.clone(),
        Some("preliminary") => crate::master_fetch::localEarlyMaster(&state.master_path)
            .map(|early| early.path)
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    "no preliminary master is currently available",
                )
            })?,
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid master selector; expected live or preliminary",
            ));
        }
    };
    let sql = query.sql;
    let response = tokio::task::spawn_blocking(move || execute_sql_query(&master_path, &sql))
        .await
        .map_err(|error| internal_error(format!("failed to join SQL task: {error}")))?
        .map_err(internal_error)?;

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );

    Ok((headers, Json(response)).into_response())
}

async fn get_versioned_resource(
    State(state): State<AppState>,
    Path((version, file_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    validate_resource_version(&version)?;
    let current_manifest = read_manifest(&state.data_dir).map_err(internal_error)?;
    let manifest = if version == current_manifest.version {
        current_manifest
    } else {
        read_version_manifest(&state.data_dir, &version).map_err(internal_error)?
    };
    resource_response(
        &state.data_dir,
        &state.data_dir,
        &manifest,
        &version,
        &file_name,
        true,
        false,
        true,
    )
    .await
}

async fn get_versioned_planner_resource(
    State(state): State<AppState>,
    Path((version, file_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    validate_resource_version(&version)?;
    let planner_dir = state.data_dir.join("planner");
    let current_manifest = read_manifest(&planner_dir).map_err(internal_error)?;
    let manifest = if version == current_manifest.version {
        current_manifest
    } else {
        read_version_manifest(&planner_dir, &version).map_err(internal_error)?
    };
    resource_response(
        &state.data_dir,
        &planner_dir,
        &manifest,
        &version,
        &file_name,
        true,
        state.protected,
        false,
    )
    .await
}

/// `set_dir` is the folder of the set the manifest belongs to; its files may be stored in the data
/// directory's blobs.
async fn resource_response(
    data_dir: &FsPath,
    set_dir: &FsPath,
    manifest: &ResourceManifest,
    version: &str,
    file_name: &str,
    immutable: bool,
    protected: bool,
    public_only: bool,
) -> Result<Response, ApiError> {
    let logical_file_name = normalize_file_name(file_name)?;
    if public_only && !is_public_resource(logical_file_name) {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "unknown resource"));
    }
    let artifact = manifest
        .artifacts
        .iter()
        .find(|artifact| artifact.name == logical_file_name)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("unknown resource {}", file_name),
            )
        })?;

    let gzip_path = resource_storage::artifactPath(data_dir, set_dir, version, artifact);
    let gzip_bytes = fs::read(&gzip_path).await.map_err(|error| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("failed to read {}: {}", gzip_path.display(), error),
        )
    })?;

    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, header_value(&artifact.content_type)?);
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(resource_cache_control(protected, immutable)),
    );
    headers.insert(ETAG, header_value(&artifact.etag)?);
    headers.insert(
        VARY,
        HeaderValue::from_static(resource_vary_header(protected)),
    );
    headers.insert(CONTENT_LENGTH, header_value(gzip_bytes.len())?);
    Ok((headers, gzip_bytes).into_response())
}

fn is_public_resource(file_name: &str) -> bool {
    file_name != "jp_news_events.json" && !file_name.starts_with("planner_")
}

fn manifest_cache_control(protected: bool) -> &'static str {
    if protected {
        "private, max-age=60, stale-while-revalidate=86400"
    } else {
        "public, max-age=60, s-maxage=300, stale-while-revalidate=86400"
    }
}

fn resource_cache_control(protected: bool, immutable: bool) -> &'static str {
    match (protected, immutable) {
        (true, true) => "private, max-age=31536000, immutable",
        (true, false) => "private, max-age=60, stale-while-revalidate=86400",
        (false, true) => "public, max-age=31536000, immutable",
        (false, false) => "public, max-age=60, s-maxage=300, stale-while-revalidate=86400",
    }
}

fn protected_vary_header(protected: bool) -> &'static str {
    if protected {
        "Origin, Referer, Cookie, X-Browser-Proof"
    } else {
        "Accept-Encoding"
    }
}

fn resource_vary_header(protected: bool) -> &'static str {
    if protected {
        "Accept-Encoding, Origin, Referer, Cookie, X-Browser-Proof"
    } else {
        "Accept-Encoding"
    }
}

fn normalize_file_name(file_name: &str) -> Result<&str, ApiError> {
    let valid = file_name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'));
    if !valid {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid resource file name",
        ));
    }

    if let Some(logical_file_name) = file_name.strip_suffix(".json.gz") {
        return Ok(&file_name[..logical_file_name.len() + ".json".len()]);
    }

    if file_name.ends_with(".json") {
        return Ok(file_name);
    }

    Err(ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid resource file name",
    ))
}

fn validate_read_only_sql(sql: &str) -> Result<(), ApiError> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "missing sql query"));
    }

    if trimmed.len() > MAX_SQL_LENGTH {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("sql query exceeds {} characters", MAX_SQL_LENGTH),
        ));
    }

    let without_trailing_semicolon = trimmed.strip_suffix(';').unwrap_or(trimmed).trim_end();
    if without_trailing_semicolon.contains(';') {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "only a single SQL statement is allowed",
        ));
    }

    let first_keyword = without_trailing_semicolon
        .split(|character: char| !character.is_ascii_alphabetic())
        .find(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "missing sql query"))?;

    if !matches!(first_keyword.as_str(), "select" | "with") {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "only SELECT or WITH queries are allowed",
        ));
    }

    Ok(())
}

fn execute_sql_query(master_path: &FsPath, sql: &str) -> Result<SqlQueryResponse> {
    let connection = Connection::open_with_flags(master_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = connection.prepare(sql)?;

    if statement.column_count() == 0 {
        anyhow::bail!("SQL query must return rows");
    }

    let columns = statement
        .column_names()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let mut rows = statement.query([])?;
    let mut values = Vec::new();
    let mut truncated = false;

    while let Some(row) = rows.next()? {
        if values.len() >= MAX_SQL_ROWS {
            truncated = true;
            break;
        }

        let mut output_row = Vec::with_capacity(columns.len());
        for index in 0..columns.len() {
            output_row.push(sqliteValueToJson(row.get_ref(index)?));
        }
        values.push(output_row);
    }

    Ok(SqlQueryResponse {
        columns,
        rows: values,
        truncated,
    })
}

fn header_value(value: impl ToString) -> Result<HeaderValue, ApiError> {
    HeaderValue::from_str(&value.to_string()).map_err(internal_error)
}

fn internal_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    #[allow(non_snake_case)]
    async fn jpSetIsServedBelowItsOwnPathBesideTheGlobalOne() {
        use crate::pipeline::{MasterInfo, ResourceArtifact, ResourceManifest};
        use axum::http::StatusCode;
        let root = std::env::temp_dir().join(format!(
            "jp-resource-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manifest = |route: &str, file: &str| ResourceManifest {
            version: "v1".into(),
            generated_at: "test".into(),
            base_path: format!("{route}/v1"),
            master: MasterInfo {
                marker: "test".into(),
                sha256: "a".repeat(64),
                path: None,
                bytes: None,
            },
            preliminary_master: None,
            inputs: Default::default(),
            artifacts: vec![ResourceArtifact {
                name: file.into(),
                path: format!("{route}/v1/{file}.gz"),
                current_path: format!("{route}/current/{file}.gz"),
                content_type: "application/json; charset=utf-8".into(),
                content_encoding: "gzip".into(),
                etag: "\"sha256-test\"".into(),
                sha256: "test".into(),
                json_bytes: 2,
                gzip_bytes: 2,
            }],
        };
        // Each set has a file the other lacks, so a mixed-up folder would show.
        for (folder, route, file, body) in [
            (root.clone(), "/resources/en", "skills.json", "global"),
            (root.join("jp"), "/resources/jp", "factors.json", "jp"),
        ] {
            std::fs::create_dir_all(folder.join("v1")).unwrap();
            let bytes = serde_json::to_vec(&manifest(route, file)).unwrap();
            std::fs::write(folder.join("manifest.json"), &bytes).unwrap();
            std::fs::write(folder.join("v1/manifest.json"), &bytes).unwrap();
            std::fs::write(folder.join(format!("v1/{file}.gz")), body).unwrap();
        }

        let state = super::AppState {
            data_dir: root.clone(),
            master_path: root.join("live.mdb"),
            protected: true,
        };
        let app = super::resource_router(state, true);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let get = |path: &str| client.get(format!("{origin}{path}")).send();

        let response = get("/resources/jp/manifest.json").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let etag = response.headers()[super::ETAG].clone();
        let served: ResourceManifest = response.json().await.unwrap();
        assert_eq!(served.base_path, "/resources/jp/v1");
        let response = client
            .get(format!("{origin}/resources/jp/manifest.json"))
            .header(super::IF_NONE_MATCH, etag)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        let response = get("/resources/jp/current/factors.json").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"jp");
        let response = get("/resources/jp/v1/factors.json").await.unwrap();
        assert_eq!(
            response.headers()[super::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"jp");

        // Neither set answers for the other's file.
        let response = get("/resources/jp/current/skills.json").await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        for global_path in ["/resources/en", "/resources"] {
            let response = get(&format!("{global_path}/current/factors.json"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{global_path}");
            let response = get(&format!("{global_path}/current/skills.json"))
                .await
                .unwrap();
            assert_eq!(
                response.bytes().await.unwrap().as_ref(),
                b"global",
                "{global_path}"
            );
        }

        // The JP master is served from `masters/` once stored, and is a 404 before.
        let response = get("/resources/jp/current/master.mdb.gz").await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let master = crate::resource_storage::masterFile(&root, &"a".repeat(64), true);
        std::fs::create_dir_all(master.parent().unwrap()).unwrap();
        std::fs::write(&master, b"jp-mdb").unwrap();
        for (path, cache_control) in [
            (
                "/resources/jp/current/master.mdb.gz",
                "public, max-age=60, s-maxage=300, stale-while-revalidate=86400",
            ),
            (
                "/resources/jp/v1/master.mdb.gz",
                "public, max-age=31536000, immutable",
            ),
        ] {
            let response = get(path).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let headers = response.headers();
            assert_eq!(headers[super::CACHE_CONTROL], cache_control);
            assert_eq!(headers[super::CONTENT_TYPE], "application/vnd.sqlite3");
            assert_eq!(headers[super::CONTENT_ENCODING], "gzip");
            assert_eq!(
                headers[super::ETAG],
                format!("\"sha256-{}\"", "a".repeat(64)).as_str()
            );
            assert_eq!(response.bytes().await.unwrap().as_ref(), b"jp-mdb");
        }

        // Dot segments sent over the wire cannot escape `jp/` to the Global manifest or serve
        // mutable `current` as immutable. Raw HTTP avoids reqwest normalizing `%2e%2e` client-side.
        let addr = origin.strip_prefix("http://").unwrap();
        for bad_path in [
            "/resources/jp/%2e%2e/master.mdb.gz",
            "/resources/jp/%2e/master.mdb.gz",
            "/resources/jp/%2e%2e/skills.json",
        ] {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    format!(
                        "GET {bad_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).await.unwrap();
            assert!(
                raw.starts_with("HTTP/1.1 400 "),
                "{bad_path} -> {:?}",
                raw.lines().next()
            );
        }

        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn masterDatabaseIsPublicAndManifestSupportsConditionalChecks() {
        use crate::pipeline::{MasterInfo, ResourceManifest};
        use axum::http::StatusCode;
        let root = std::env::temp_dir().join(format!(
            "simulator-resource-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("test-v1")).unwrap();
        let manifest = ResourceManifest {
            version: "test-v1".into(),
            generated_at: "test".into(),
            base_path: "/resources/test-v1".into(),
            master: MasterInfo {
                marker: "test".into(),
                sha256: "a".repeat(64),
                path: Some("/resources/simulator/test-v1/master.mdb.gz".into()),
                bytes: Some(3),
            },
            preliminary_master: None,
            inputs: Default::default(),
            artifacts: vec![],
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        std::fs::write(root.join("manifest.json"), &bytes).unwrap();
        std::fs::write(root.join("test-v1/manifest.json"), &bytes).unwrap();
        std::fs::write(root.join("test-v1/master.mdb.gz"), b"mdb").unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for protected in [true, false] {
            let state = super::AppState {
                data_dir: root.clone(),
                master_path: root.join("live.mdb"),
                protected,
            };
            let app = super::resource_router(state, protected);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let response = client
                .get(format!("{origin}/resources/manifest.json"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let etag = response.headers()[super::ETAG].clone();
            let response = client
                .get(format!("{origin}/resources/manifest.json"))
                .header(super::IF_NONE_MATCH, etag)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
            assert!(response.bytes().await.unwrap().is_empty());
            let response = client
                .get(format!(
                    "{origin}/resources/simulator/test-v1/master.mdb.gz"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[super::CACHE_CONTROL],
                "public, max-age=31536000, immutable"
            );
            assert_eq!(response.bytes().await.unwrap().as_ref(), b"mdb");
            task.abort();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn theGlobalSetIsServedBelowEnAndAtItsOldPaths() {
        use crate::pipeline::{MasterInfo, ResourceArtifact, ResourceManifest};
        use axum::http::StatusCode;
        let root = std::env::temp_dir().join(format!(
            "global-resource-paths-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("test-v1")).unwrap();
        let manifest = ResourceManifest {
            version: "test-v1".into(),
            generated_at: "test".into(),
            base_path: "/resources/en/test-v1".into(),
            master: MasterInfo {
                marker: "test".into(),
                sha256: "a".repeat(64),
                path: None,
                bytes: None,
            },
            preliminary_master: None,
            inputs: Default::default(),
            artifacts: vec![ResourceArtifact {
                name: "factors.json".into(),
                path: "/resources/en/test-v1/factors.json.gz".into(),
                current_path: "/resources/en/current/factors.json.gz".into(),
                content_type: "application/json; charset=utf-8".into(),
                content_encoding: "gzip".into(),
                etag: "\"sha256-test\"".into(),
                sha256: "test".into(),
                json_bytes: 2,
                gzip_bytes: 2,
            }],
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        std::fs::write(root.join("manifest.json"), &manifest_bytes).unwrap();
        std::fs::write(root.join("test-v1/manifest.json"), &manifest_bytes).unwrap();
        std::fs::write(root.join("test-v1/factors.json.gz"), b"gz").unwrap();
        let state = super::AppState {
            data_dir: root.clone(),
            master_path: root.join("live.mdb"),
            protected: true,
        };
        let app = super::resource_router(state, true);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let mut answers = Vec::new();
        for path in [
            "/resources/en/manifest.json",
            "/resources/en/current/factors.json.gz",
            "/resources/en/test-v1/factors.json.gz",
            "/resources/manifest.json",
            "/resources/current/factors.json.gz",
            "/resources/test-v1/factors.json.gz",
        ] {
            let response = client.get(format!("{origin}{path}")).send().await.unwrap();
            let status = response.status();
            answers.push((path, status, response.bytes().await.unwrap().to_vec()));
        }

        for (path, status, body) in &answers {
            assert_eq!(*status, StatusCode::OK, "{path}");
            let expected = match path.ends_with("manifest.json") {
                true => manifest_bytes.as_slice(),
                false => b"gz".as_slice(),
            };
            assert_eq!(body.as_slice(), expected, "{path}");
        }
        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn filesAreServedFromBlobsAndFromVersionsInTheOldLayout() {
        use crate::pipeline::{MasterInfo, ResourceArtifact, ResourceManifest};
        use axum::http::StatusCode;
        let root = std::env::temp_dir().join(format!(
            "blob-resource-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manifest = |route: &str, version: &str, file: &str, sha256: &str| ResourceManifest {
            version: version.into(),
            generated_at: "test".into(),
            base_path: format!("{route}/{version}"),
            master: MasterInfo {
                marker: "test".into(),
                sha256: sha256.repeat(64),
                path: None,
                bytes: None,
            },
            preliminary_master: None,
            inputs: Default::default(),
            artifacts: vec![ResourceArtifact {
                name: file.into(),
                path: format!("{route}/{version}/{file}.gz"),
                current_path: format!("{route}/current/{file}.gz"),
                content_type: "application/json; charset=utf-8".into(),
                content_encoding: "gzip".into(),
                etag: format!("\"sha256-{version}\""),
                sha256: sha256.repeat(64),
                json_bytes: 2,
                gzip_bytes: 2,
            }],
        };
        // v2 is in the blob layout, v1 keeps its files in its version folder.
        let write = |folder: std::path::PathBuf,
                     current: &ResourceManifest,
                     older: &[&ResourceManifest]| {
            for manifest in std::iter::once(current).chain(older.iter().copied()) {
                std::fs::create_dir_all(folder.join(&manifest.version)).unwrap();
                let bytes = serde_json::to_vec(manifest).unwrap();
                std::fs::write(folder.join(&manifest.version).join("manifest.json"), bytes)
                    .unwrap();
            }
            std::fs::write(
                folder.join("manifest.json"),
                serde_json::to_vec(current).unwrap(),
            )
            .unwrap();
        };
        write(
            root.clone(),
            &manifest("/resources/en", "v2", "skills.json", "b"),
            &[&manifest("/resources/en", "v1", "skills.json", "a")],
        );
        write(
            root.join("planner"),
            &manifest("/resources/planner", "v2", "planner_core.json", "c"),
            &[],
        );
        // The same JSON in two sets is one blob.
        write(
            root.join("jp"),
            &manifest("/resources/jp", "j1", "factors.json", "b"),
            &[],
        );
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::create_dir_all(root.join("masters")).unwrap();
        std::fs::write(
            root.join("blobs")
                .join(format!("{}.json.gz", "b".repeat(64))),
            b"blob",
        )
        .unwrap();
        std::fs::write(
            root.join("blobs")
                .join(format!("{}.json.gz", "c".repeat(64))),
            b"plan",
        )
        .unwrap();
        std::fs::write(
            root.join("masters")
                .join(format!("{}.mdb.gz", "b".repeat(64))),
            b"new-mdb",
        )
        .unwrap();
        std::fs::write(root.join("v1/skills.json.gz"), b"legacy").unwrap();
        std::fs::write(root.join("v1/master.mdb.gz"), b"old-mdb").unwrap();

        let state = super::AppState {
            data_dir: root.clone(),
            master_path: root.join("live.mdb"),
            protected: false,
        };
        let app = super::resource_router(state, false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        for (path, body, etag) in [
            (
                "/resources/en/current/skills.json.gz",
                "blob",
                "\"sha256-v2\"",
            ),
            ("/resources/en/v2/skills.json.gz", "blob", "\"sha256-v2\""),
            ("/resources/en/v1/skills.json.gz", "legacy", "\"sha256-v1\""),
            (
                "/resources/jp/current/factors.json.gz",
                "blob",
                "\"sha256-j1\"",
            ),
            (
                "/resources/planner/current/planner_core.json.gz",
                "plan",
                "\"sha256-v2\"",
            ),
            (
                "/resources/planner/v2/planner_core.json.gz",
                "plan",
                "\"sha256-v2\"",
            ),
        ] {
            let response = client.get(format!("{origin}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()[super::ETAG], etag, "{path}");
            assert_eq!(
                response.headers()[super::CONTENT_ENCODING],
                "gzip",
                "{path}"
            );
            assert_eq!(
                response.headers()[super::CONTENT_LENGTH],
                body.len().to_string().as_str(),
                "{path}"
            );
            assert_eq!(
                response.bytes().await.unwrap().as_ref(),
                body.as_bytes(),
                "{path}"
            );
        }
        for (version, body, sha256) in [("v2", "new-mdb", "b"), ("v1", "old-mdb", "a")] {
            let response = client
                .get(format!(
                    "{origin}/resources/simulator/{version}/master.mdb.gz"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{version}");
            assert_eq!(
                response.headers()[super::ETAG],
                format!("\"sha256-{}\"", sha256.repeat(64)).as_str()
            );
            assert_eq!(response.bytes().await.unwrap().as_ref(), body.as_bytes());
        }

        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn masterHistoryIsPublicWithResourceCacheRules() {
        use axum::http::StatusCode;
        let root = std::env::temp_dir().join(format!(
            "master-history-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("masterdata/diffs")).unwrap();
        std::fs::write(root.join("masterdata/versions.json"), b"[]").unwrap();
        std::fs::write(root.join("masterdata/diffs/0123456789ab.json.gz"), b"gz").unwrap();
        let state = super::AppState {
            data_dir: root.clone(),
            master_path: root.join("live.mdb"),
            protected: true,
        };
        let app = super::resource_router(state, true);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let versions = client
            .get(format!("{origin}/resources/masterdata/versions.json"))
            .send()
            .await
            .unwrap();
        let diff = client
            .get(format!(
                "{origin}/resources/masterdata/diffs/0123456789ab.json.gz"
            ))
            .send()
            .await
            .unwrap();
        let invalid_diff = client
            .get(format!(
                "{origin}/resources/masterdata/diffs/..%2Fversions.json.gz"
            ))
            .send()
            .await
            .unwrap();
        let missing_diff = client
            .get(format!(
                "{origin}/resources/masterdata/diffs/ffffffffffff.json.gz"
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(versions.status(), StatusCode::OK);
        assert_eq!(
            versions.headers()[super::CACHE_CONTROL],
            "public, max-age=60, s-maxage=300, stale-while-revalidate=86400"
        );
        assert_eq!(versions.bytes().await.unwrap().as_ref(), b"[]");
        assert_eq!(diff.status(), StatusCode::OK);
        assert_eq!(
            diff.headers()[super::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(diff.headers()[super::CONTENT_ENCODING], "gzip");
        assert_eq!(invalid_diff.status(), StatusCode::BAD_REQUEST);
        assert_eq!(missing_diff.status(), StatusCode::NOT_FOUND);
        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[allow(non_snake_case)]
    async fn preliminaryMasterEndpointsServeSnapshotVersionsAndSql() {
        use crate::master_fetch::EarlyMasterMeta;
        use crate::pipeline::{MasterInfo, PreliminaryMasterInfo, ResourceManifest};
        use axum::http::StatusCode;
        use rusqlite::Connection;

        let root = std::env::temp_dir().join(format!(
            "preliminary-master-api-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("v1")).unwrap();
        std::fs::create_dir_all(root.join("masters")).unwrap();
        std::fs::create_dir_all(root.join("masterdata")).unwrap();

        let live_path = root.join("master.mdb");
        let early_path = crate::master_fetch::earlyMasterPath(&live_path);
        let create_db = |path: &std::path::Path, tag: &str| {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE probe (tag TEXT); INSERT INTO probe VALUES ('{tag}');"
            ))
            .unwrap();
        };
        create_db(&live_path, "live-10008790");
        create_db(&early_path, "early-10008800");
        std::fs::write(root.join("master.mdb.version"), "1.35.5:10008790").unwrap();
        let early_meta = EarlyMasterMeta {
            resource_version: "10008800".into(),
            live_resource_version: "10008790".into(),
            detected_at: "2026-11-24T19:35:00Z".into(),
            last_modified: Some("Tue, 24 Nov 2026 19:00:00 GMT".into()),
        };
        std::fs::write(
            early_path.with_extension("mdb.version"),
            serde_json::to_vec(&early_meta).unwrap(),
        )
        .unwrap();

        let early_sha = "e".repeat(64);
        std::fs::write(
            root.join("masters").join(format!("{early_sha}.mdb.gz")),
            b"early-gz",
        )
        .unwrap();
        let manifest = ResourceManifest {
            version: "v1".into(),
            generated_at: "test".into(),
            base_path: "/resources/en/v1".into(),
            master: MasterInfo {
                marker: "1.35.5:10008790".into(),
                sha256: "a".repeat(64),
                path: None,
                bytes: None,
            },
            preliminary_master: Some(PreliminaryMasterInfo {
                marker: "cdn:10008800".into(),
                resource_version: "10008800".into(),
                live_resource_version: "10008790".into(),
                detected_at: "2026-11-24T19:35:00Z".into(),
                cdn_last_modified: Some("Tue, 24 Nov 2026 19:00:00 GMT".into()),
                sha256: early_sha.clone(),
                short_hash: early_sha[..12].into(),
                path: "/resources/masterdata/preliminary/v1/master.mdb.gz".into(),
                current_path: "/resources/masterdata/preliminary/master.mdb.gz".into(),
                bytes: 8,
            }),
            inputs: Default::default(),
            artifacts: vec![],
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        std::fs::write(root.join("manifest.json"), &manifest_bytes).unwrap();
        std::fs::write(root.join("v1/manifest.json"), &manifest_bytes).unwrap();

        let state = super::AppState {
            data_dir: root.clone(),
            master_path: live_path.clone(),
            protected: false,
        };
        let app = super::resource_router(state, false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Missing preliminary-versions.json defaults cleanly to an empty array.
        let empty_versions = client
            .get(format!(
                "{origin}/resources/masterdata/preliminary-versions.json"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(empty_versions.status(), StatusCode::OK);
        assert_eq!(empty_versions.bytes().await.unwrap().as_ref(), b"[]");

        // Writing the history file exposes it immediately.
        let versions_payload = br#"[{"resource_version":"10008800"}]"#;
        std::fs::write(
            root.join("masterdata/preliminary_versions.json"),
            versions_payload,
        )
        .unwrap();
        let versions = client
            .get(format!(
                "{origin}/resources/masterdata/preliminary-versions.json"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(versions.status(), StatusCode::OK);
        assert_eq!(
            versions.headers()[super::CACHE_CONTROL],
            "public, max-age=60, s-maxage=300, stale-while-revalidate=86400"
        );
        assert_eq!(versions.bytes().await.unwrap().as_ref(), versions_payload);

        // Current and versioned preliminary master snapshots serve with expected cache rules.
        let current_mdb = client
            .get(format!(
                "{origin}/resources/masterdata/preliminary/master.mdb.gz"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(current_mdb.status(), StatusCode::OK);
        assert_eq!(
            current_mdb.headers()[super::CONTENT_TYPE],
            "application/vnd.sqlite3"
        );
        assert_eq!(current_mdb.headers()[super::CONTENT_ENCODING], "gzip");
        assert_eq!(
            current_mdb.headers()[super::CACHE_CONTROL],
            "public, max-age=60, s-maxage=300, stale-while-revalidate=86400"
        );
        assert_eq!(
            current_mdb.headers()[super::ETAG],
            format!("\"sha256-{early_sha}\"").as_str()
        );
        assert_eq!(current_mdb.bytes().await.unwrap().as_ref(), b"early-gz");

        let versioned_mdb = client
            .get(format!(
                "{origin}/resources/masterdata/preliminary/v1/master.mdb.gz"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(versioned_mdb.status(), StatusCode::OK);
        assert_eq!(
            versioned_mdb.headers()[super::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(versioned_mdb.bytes().await.unwrap().as_ref(), b"early-gz");

        // SQL queries default to live, switch to early-master.mdb on master=preliminary, and reject unknown selectors.
        let live_sql: serde_json::Value = client
            .get(format!(
                "{origin}/resources/current/sql?sql=SELECT%20tag%20FROM%20probe"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(live_sql["rows"][0][0], "live-10008790");

        let prelim_sql: serde_json::Value = client
            .get(format!(
                "{origin}/resources/current/sql?master=preliminary&sql=SELECT%20tag%20FROM%20probe"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(prelim_sql["rows"][0][0], "early-10008800");

        let bad_selector = client
            .get(format!(
                "{origin}/resources/current/sql?master=bogus&sql=SELECT%201"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_selector.status(), StatusCode::BAD_REQUEST);

        task.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    use super::{
        is_public_resource, manifest_cache_control, resource_cache_control, resource_vary_header,
        validate_read_only_sql,
    };

    #[test]
    fn allows_select_queries() {
        assert!(validate_read_only_sql("SELECT 1").is_ok());
        assert!(validate_read_only_sql("WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
    }

    #[test]
    fn rejects_non_select_queries() {
        assert!(validate_read_only_sql("INSERT INTO card_data VALUES (1)").is_err());
        assert!(validate_read_only_sql("DELETE FROM card_data").is_err());
    }

    #[test]
    fn rejects_multiple_statements() {
        assert!(validate_read_only_sql("SELECT 1; SELECT 2").is_err());
    }

    #[test]
    fn protected_resources_are_not_shared_cacheable() {
        assert_eq!(
            manifest_cache_control(true),
            "private, max-age=60, stale-while-revalidate=86400"
        );
        assert_eq!(
            resource_cache_control(true, true),
            "private, max-age=31536000, immutable"
        );
        assert_eq!(
            resource_vary_header(true),
            "Accept-Encoding, Origin, Referer, Cookie, X-Browser-Proof"
        );
    }

    #[test]
    fn internal_resources_keep_public_cache_headers() {
        assert_eq!(
            manifest_cache_control(false),
            "public, max-age=60, s-maxage=300, stale-while-revalidate=86400"
        );
        assert_eq!(
            resource_cache_control(false, true),
            "public, max-age=31536000, immutable"
        );
    }

    #[test]
    fn raw_news_and_planner_artifacts_are_never_public_resources() {
        assert!(!is_public_resource("jp_news_events.json"));
        assert!(!is_public_resource("planner_rewards.json"));
        assert!(is_public_resource("banner_timeline.json"));
    }
}
