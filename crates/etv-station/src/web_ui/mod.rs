//! The station's web dashboard, served by `etv-station --serve-ui`: one page
//! at `/` with a tab bar (Channels, Edit, Guide, Health) and, on Channels, a rail of
//! every lineup channel. A channel's Schedule is its review — the airings
//! the daemon has published and aired, a projection past them on request, and
//! why each airing is on it (`channel`); its Pools lists every pool with its sources, config, taste
//! profile and ranking, and lets a person try profile edits in a draft
//! (`pools`). The rail is the lineup in `station.yaml` order (`lineup`).
//!
//! A channel's Blocks, Bumpers and Preview views read the same review and graphics routes; a row's
//! item inspector also asks `GET /api/entries/{id}/arr` for Radarr's or Sonarr's record (`arr`).
//!
//! The page's routes and the API's use the same nouns in the same order: the
//! page's `#/channels/{ch}/schedule` is answered by
//! `GET /api/channels/{ch}/review`, so a URL read off the page names its
//! endpoint. `{ch}` is the channel's lineup key, percent-encoded when it holds
//! a `/`.
//!
//! The Edit tab (`edit`, `apply`, `preview`) is the one page that writes a channel file: it reads the
//! deployed `channel.yaml`, checks edited text with the daemon's loader, previews what applying
//! would change and rewind, and applies it.
//! Otherwise nothing here writes to the station's config or data: a draft's profile
//! edits live in this process's memory, stills cache under the OS temp
//! directory and projections under the data volume beside the catalog. The server listens on the network in the container with no
//! auth of its own, so every channel a request names is checked against the
//! lineup. Requests are served one at a time on one thread; simulations run on
//! `projection`'s worker thread and stills on their own threads, and the
//! container runs the whole process at `nice 19` so the channels' transcodes
//! always come first. A channel's Graphics page renders its overlay and bumper
//! scripts the same way (`graphics`): `GET /api/channels/{ch}/graphics` lists
//! them, `POST /api/channels/{ch}/graphics/render` queues a render on its own
//! worker, and `GET /api/renders/{render}` answers 202 until it lands. `GET /api/health` returns what this process was started
//! with, including the ETV-next URL the Guide reads from (`ETV_NEXT_URL`). `GET
//! /api/airings/{airing}/audit` returns the stored audit record of one real
//! airing, which is how the Guide answers "why is this on" (`airing`).
//! `GET /assets/hls.min.js` serves the hls.js copy embedded in the binary, which
//! the Guide's player loads for browsers that cannot play HLS natively.
//! `POST /mcp` serves the same routes to an MCP client (`mcp`).
//! `GET /api/health/channels` is the Health tab: each channel's encoder verdict,
//! ETV-next's failure state and its last stall (`health`).

mod airing;
mod apply;
mod arr;
mod channel;
mod chapters;
mod edit;
mod find;
mod entry_file;
mod graphics;
mod health;
mod lineup;
mod mcp;
mod pools;
mod preview;
mod projection;
mod real;

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::account::AccountScope;
use crate::catalog::{Catalog, Entry as CatalogEntry, TagNs};
use crate::config::{self, Pool};
use crate::profile::ProfileEntry;
use crate::score::{GrantedCapabilities, PickedItem, ScoreCache, ScoreInputs};
use crate::tune_in_still::{MediaRemap, Neighbours, StillJpeg, TuneInStill, Unavailable};
use airing::api_airing_audit;
use apply::{api_apply, api_apply_status};
use channel::{ReviewState, api_channel_review, still_reply};
use edit::{api_file, api_pool_block, api_pool_save, api_profile, api_validate};
use graphics::{
    api_channel_graphics, api_graphics_render, api_render, render_file, respond_render_file,
};
pub use health::HealthSources;
use health::api_health_channels;
use lineup::api_lineup;
use pools::{
    PoolState, api_audio_fact, api_draft_discard, api_draft_edit, api_draft_open, api_health_audio,
    api_pools, api_search_item, api_search_keyword, api_search_tag, draft_yaml,
    scored_channel_count,
};
use preview::api_preview;
use serde_json::{Value, json};
use tiny_http::Method;

/// How [`serve`] was started. `etv-station --serve-ui` builds this from its
/// flags and the station config.
pub struct Options {
    /// The station config whose lineup the dashboard steps through, in its order.
    pub station: PathBuf,
    /// The station's catalog sqlite database, opened read-only.
    pub catalog: PathBuf,
    /// In-development plugin scripts a pool's `plugin:` is looked up in by
    /// file name (see `pools`). `None` scores with the deployed scripts.
    pub plugins_dir: Option<PathBuf>,
    /// Address to listen on: loopback locally, `0.0.0.0` in the container.
    pub bind: IpAddr,
    pub port: u16,
    /// Where `GET /api/health/channels` reads from (`health`).
    pub health: HealthSources,
}

struct AppState {
    catalog: Catalog,
    options: Options,
    pools: PoolState,
    review: ReviewState,
    /// The `/mcp` endpoint; `None` where no server is listening (the router's tests).
    mcp: Option<mcp::Mcp>,
    /// Radarr and Sonarr, for the item inspector.
    arr: arr::ArrEnv,
    /// The plex-db-ex explorer audio facts and keywords are read from
    /// (`PLEXDB_EX_URL`).
    plexdb: Option<crate::plexdb_ex::Explorer>,
    /// The explorer's keyword list, for the keyword search, and when it was read.
    keywords: KeywordCache,
    /// The Health tab's audio coverage count (`pools::api_health_audio`).
    coverage: Arc<Mutex<pools::Coverage>>,
    /// The station's `artwork_cache_dir`, read once at start: where the item
    /// inspector finds an entry's cached Plex artwork (`entry_file`).
    artwork_dir: Option<PathBuf>,
}

/// Every stored keyword with its spellings.
pub(crate) type KeywordList = Arc<Vec<(String, Vec<String>)>>;
type KeywordCache = Mutex<Option<(std::time::Instant, KeywordList)>>;

/// Listen on `options.bind:options.port` and serve until the process ends.
/// Fails only when the catalog cannot be opened or the port cannot be bound.
pub fn serve(options: Options) -> Result<(), String> {
    if cfg!(debug_assertions) {
        tracing::warn!(
            event = "ui.debug_build",
            "running a debug build: score::pick() takes 15-22s per call against the real \
             catalog — use a release build (tools/station-ui.sh does)"
        );
    }

    let catalog = Catalog::open_readonly(&options.catalog)
        .map_err(|e| format!("open catalog {}: {e}", options.catalog.display()))?;
    let server = tiny_http::Server::http((options.bind, options.port))
        .map_err(|e| format!("bind {}:{}: {e}", options.bind, options.port))?;
    tracing::info!(
        event = "ui.listen",
        bind = %options.bind,
        port = options.port,
        station = %options.station.display(),
        catalog = %options.catalog.display(),
        plugins_dir = ?options.plugins_dir,
        "web UI listening"
    );

    let listen = server
        .server_addr()
        .to_ip()
        .ok_or("the dashboard listens on a socket with no IP address")?;
    let wait = mcp::wait_from_env();
    let mcp = mcp::Mcp::new(listen, wait)?;
    tracing::info!(
        event = "ui.mcp.listen",
        path = mcp::PATH,
        port = listen.port(),
        tools = mcp::TOOLS.len(),
        wait_secs = wait.as_secs(),
        "MCP endpoint listening"
    );

    let plexdb = crate::plexdb_ex::Explorer::from_env();
    let review = ReviewState::new(
        options.station.clone(),
        options.catalog.clone(),
        plexdb.clone(),
    );
    review.sims.spawn();
    let artwork_dir = crate::config::load_for_inspection(&options.station)
        .ok()
        .and_then(|s| s.station.artwork_cache_dir)
        .map(PathBuf::from);
    let mut state = AppState {
        catalog,
        pools: PoolState::default(),
        review,
        options,
        mcp: Some(mcp),
        arr: arr::ArrEnv::from_env(),
        plexdb,
        keywords: Default::default(),
        coverage: Default::default(),
        artwork_dir,
    };
    run(&server, &mut state);
    Ok(())
}

/// Answer requests until the server is dropped.
fn run(server: &tiny_http::Server, state: &mut AppState) {
    for request in server.incoming_requests() {
        handle(state, request);
    }
}

/// `GET /api/health`: what this process serves from, and whether the station
/// config still loads — the state query the gate reads.
/// 503 when the station config does not load, so a status check that reads
/// only the code sees a broken config as down.
fn api_health(state: &AppState) -> (u16, Value) {
    let o = &state.options;
    let channels = scored_channel_count(&o.station);
    let status = if channels.is_ok() { 200 } else { 503 };
    let sims = state.review.sims.stats();
    let body = json!({
        "projections": {
            "in_memory": sims.in_memory,
            "queued": sims.queued,
            "running": sims.running,
        },
        "ok": channels.is_ok(),
        "station": o.station.display().to_string(),
        "catalog": o.catalog.display().to_string(),
        "plugins_dir": o.plugins_dir.as_ref().map(|p| p.display().to_string()),
        "bind": o.bind.to_string(),
        "port": o.port,
        "tunable_channels": channels.as_ref().ok(),
        "drafts": state.pools.draft_count(),
        "error": channels.err(),
        "revision": std::env::var("ETV_STATION_REVISION").ok(),
        "build_time": std::env::var("ETV_STATION_CREATED").ok().filter(|t| !t.is_empty()),
        "etv_next_url": std::env::var("ETV_NEXT_URL").ok().filter(|u| !u.is_empty()),
        "mcp": mcp::health(state.mcp.as_ref()),
    });
    (status, body)
}

/// What a request is answered with. [`dispatch`] decides it without touching
/// the socket, so a test drives the router directly.
enum Reply {
    Json(u16, Value),
    Html(&'static str),
    /// A pool's profile as YAML, pasted into a `channel.yaml` by hand.
    Yaml(String),
    /// A script the page loads from this server, so playback needs no CDN.
    Script(&'static str),
    /// A still rendered (or read back) under this id in this directory, on its
    /// own thread by [`channel::respond_still`]: a review's tune-in still or an
    /// inspector thumbnail.
    Still(PathBuf, String, Box<TuneInStill>),
    /// A JSON answer that may block (a probe of a file on a network mount),
    /// computed on its own thread so the router keeps serving.
    OffThread(Box<dyn FnOnce() -> (u16, Value) + Send>),
    /// A finished Graphics render's PNG or mp4.
    RenderFile(PathBuf, &'static str),
}

fn handle(state: &mut AppState, mut request: tiny_http::Request) {
    let method = request.method().clone();
    let url = request.url().to_string();
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (url.clone(), String::new()),
    };

    if path == mcp::PATH {
        match &state.mcp {
            Some(mcp) => mcp.serve(request),
            None => respond_json(
                request,
                404,
                &json!({"error": format!("no route: {} {}", method, path)}),
            ),
        }
        return;
    }

    let content_type = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Content-Type"))
        .map(|h| h.value.to_string());
    if let Some(Reply::Json(status, refusal)) =
        reject_non_json_post(&method, content_type.as_deref())
    {
        tracing::info!(
            event = "ui.request",
            method = %method,
            path = %path,
            status,
            content_type = content_type.as_deref(),
            "POST refused: not application/json"
        );
        respond_json(request, status, &refusal);
        return;
    }

    let mut body = String::new();
    if matches!(method, Method::Post) {
        let _ = std::io::Read::read_to_string(request.as_reader(), &mut body);
    }

    let range = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.to_string());
    let began = std::time::Instant::now();
    match dispatch(state, &method, &path, &query, &body) {
        Reply::Html(html) => respond_html(request, html),
        Reply::Yaml(text) => respond_yaml(request, text),
        Reply::Script(js) => respond_script(request, js),
        Reply::Still(dir, id, still) => channel::respond_still(dir, id, *still, request),
        Reply::OffThread(answer) => {
            std::thread::spawn(move || {
                let (status, body) = answer();
                let error = body.get("error").and_then(|e| e.as_str());
                tracing::info!(
                    event = "ui.request",
                    method = %method,
                    path = %path,
                    status,
                    error,
                    ms = began.elapsed().as_millis() as u64,
                    "request served"
                );
                respond_json(request, status, &body);
            });
        }
        Reply::RenderFile(path, content_type) => {
            respond_render_file(request, &path, content_type, range.as_deref())
        }
        Reply::Json(status, body) => {
            let error = body.get("error").and_then(|e| e.as_str());
            tracing::info!(
                event = "ui.request",
                method = %method,
                path = %path,
                status,
                error,
                ms = began.elapsed().as_millis() as u64,
                "request served"
            );
            respond_json(request, status, &body);
        }
    }
}

/// A POST that is not `application/json` is a "simple" cross-site request: a
/// page the user visits can send one to this port with no CORS preflight. JSON
/// forces the preflight, which a cross-site page cannot pass, so every POST
/// route answers 415 to anything else, before its body is read.
fn reject_non_json_post(method: &Method, content_type: Option<&str>) -> Option<Reply> {
    if *method != Method::Post {
        return None;
    }
    let media_type = content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    match media_type {
        Some(t) if t.eq_ignore_ascii_case("application/json") => None,
        _ => Some(Reply::Json(
            415,
            json!({"error": "POST bodies must be sent as Content-Type: application/json"}),
        )),
    }
}

/// The router. A handler's `Err` is a 400 naming why.
fn dispatch(state: &mut AppState, method: &Method, path: &str, query: &str, body: &str) -> Reply {
    if *method == Method::Get
        && let Some(id) = path.strip_prefix("/api/stills/")
    {
        return still_reply(state, &percent_decode(id));
    }
    if *method == Method::Get
        && let Some(airing) = path
            .strip_prefix("/api/airings/")
            .and_then(|rest| rest.strip_suffix("/audit"))
    {
        return json_reply(api_airing_audit(state, &percent_decode(airing)));
    }
    if *method == Method::Get
        && let Some((id, facet)) = path
            .strip_prefix("/api/entries/")
            .and_then(|rest| rest.rsplit_once('/'))
        && matches!(facet, "arr" | "file" | "thumb")
    {
        let id = percent_decode(id);
        let entry = match state.catalog.entry(&id) {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                return Reply::Json(404, json!({ "error": format!("no catalog entry {id:?}") }));
            }
            Err(e) => return Reply::Json(500, json!({ "error": e.to_string() })),
        };
        let sources = || {
            state
                .catalog
                .sources_for(&entry.entry_id)
                .map_err(|e| e.to_string())
        };
        return match facet {
            "file" => entry_file::file(&entry, sources()),
            "thumb" => entry_file::thumb(state, &entry, sources()),
            _ => {
                let tmdb = state
                    .catalog
                    .external_id_of(&entry.entry_id, crate::catalog::ExternalNs::Tmdb)
                    .ok()
                    .flatten();
                let (status, body) = arr::inspect(&state.arr, &entry, tmdb.as_deref());
                Reply::Json(status, body)
            }
        };
    }
    if let Some(rest) = path.strip_prefix("/api/channels/") {
        let segments: Vec<String> = rest.split('/').map(percent_decode).collect();
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        match (method, segments.as_slice()) {
            (Method::Get, [key, "review"]) => {
                return json_reply(api_channel_review(state, key, query));
            }
            (Method::Get, [key, "pools"]) => return json_reply(api_pools(state, key, query)),
            (Method::Get, [key, "file"]) => return json_reply(api_file(state, key)),
            (Method::Post, [key, "validate"]) => {
                return json_reply(api_validate(state, key, body));
            }
            (Method::Post, [key, "preview"]) => {
                return json_reply(api_preview(state, key, body));
            }
            (Method::Post, [key, "profile"]) => {
                return json_reply(api_profile(state, key, body));
            }
            (Method::Post, [key, "pool-block"]) => {
                return json_reply(api_pool_block(state, key, body));
            }
            (Method::Post, [key, "pool-save"]) => {
                return json_reply(api_pool_save(state, key, body));
            }
            (Method::Post, [key, "apply"]) => {
                return json_reply(api_apply(state, key, body));
            }
            (Method::Get, [key, "apply", "status"]) => {
                return json_reply(api_apply_status(state, key, query));
            }
            (Method::Post, [key, "drafts"]) => {
                return json_reply(api_draft_open(state, key, body));
            }
            (Method::Post, [key, "drafts", id, "edits"]) => {
                return json_reply(api_draft_edit(state, key, id, body));
            }
            (Method::Get, [key, "drafts", id, "yaml"]) => {
                return match draft_yaml(state, key, id, query) {
                    Ok(text) => Reply::Yaml(text),
                    Err((status, error)) => Reply::Json(status, json!({ "error": error })),
                };
            }
            (Method::Delete, [key, "drafts", id]) => {
                return json_reply(api_draft_discard(state, key, id));
            }
            (Method::Get, [key, "chapters"]) => {
                return json_reply(chapters::api_channel_chapters(state, key));
            }
            (Method::Get, [key, "graphics"]) => {
                return json_reply(api_channel_graphics(state, key));
            }
            (Method::Post, [key, "graphics", "render"]) => {
                return json_reply(api_graphics_render(state, key, body));
            }
            _ => {}
        }
    }
    if *method == Method::Get
        && let Some(rest) = path.strip_prefix("/api/renders/")
    {
        if let Some(id) = rest.strip_suffix("/file") {
            return match render_file(state, &percent_decode(id)) {
                Some((file, content_type)) => Reply::RenderFile(file, content_type),
                None => Reply::Json(404, json!({"error": format!("no finished render {id:?}")})),
            };
        }
        let (status, body) = api_render(state, &percent_decode(rest));
        return Reply::Json(status, body);
    }
    if *method == Method::Get
        && let Some(id) = path.strip_prefix("/api/audio/")
    {
        return json_reply(api_audio_fact(state, &percent_decode(id)));
    }
    let result = match (method, path) {
        (Method::Get, "/") => return Reply::Html(SHELL_HTML),
        (Method::Get, "/assets/hls.min.js") => return Reply::Script(HLS_JS),
        (Method::Get, "/api/health") => Ok(api_health(state)),
        (Method::Get, "/api/health/channels") => api_health_channels(state),
        (Method::Get, "/api/health/audio") => api_health_audio(state),
        (Method::Get, "/api/health/renders") => health::api_health_renders(state),
        (Method::Get, "/api/lineup") => api_lineup(state),
        (Method::Get, "/api/search/keyword") => api_search_keyword(state, query),
        (Method::Get, "/api/search/tag") => api_search_tag(state, query),
        (Method::Get, "/api/search/item") => api_search_item(state, query),
        (Method::Get, "/api/find") => find::api_find(state, query),
        (Method::Get, "/api/find/channel") => find::api_find_channel(state, query),
        (Method::Get, "/api/find/check") => find::api_find_check(state, query),
        (Method::Get, "/api/find/rank") => find::api_find_rank(state, query),
        _ => Ok((
            404,
            json!({"error": format!("no route: {} {}", method, path)}),
        )),
    };
    json_reply(result)
}

fn json_reply(result: Result<(u16, Value), String>) -> Reply {
    match result {
        Ok((status, body)) => Reply::Json(status, body),
        Err(e) => Reply::Json(400, json!({"error": e})),
    }
}

fn respond_json(request: tiny_http::Request, status: u16, body: &Value) {
    let text = body.to_string();
    let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .expect("static header");
    let response = tiny_http::Response::from_string(text)
        .with_status_code(status)
        .with_header(header);
    let _ = request.respond(response);
}

fn respond_jpeg(request: tiny_http::Request, body: Vec<u8>) {
    let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"image/jpeg"[..])
        .expect("static header");
    let response = tiny_http::Response::from_data(body).with_header(header);
    let _ = request.respond(response);
}

fn respond_yaml(request: tiny_http::Request, body: String) {
    let header =
        tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/yaml; charset=utf-8"[..])
            .expect("static header");
    let response = tiny_http::Response::from_string(body).with_header(header);
    let _ = request.respond(response);
}

fn respond_html(request: tiny_http::Request, body: &str) {
    let header =
        tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
            .expect("static header");
    let response = tiny_http::Response::from_string(body).with_header(header);
    let _ = request.respond(response);
}

fn respond_script(request: tiny_http::Request, body: &str) {
    let content_type =
        tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/javascript; charset=utf-8"[..])
            .expect("static header");
    let response = tiny_http::Response::from_string(body).with_header(content_type);
    let _ = request.respond(response);
}

/// `key=value&key2=value2`, percent-decoded, `+` read as a literal `+` (this
/// tool only ever sends plain text through these, never a form submission).
fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn percent_decode(s: &str) -> String {
    // Works on raw bytes throughout — `s[i+1..i+3]` would panic on a `%`
    // immediately followed by a multi-byte UTF-8 character (not itself
    // percent-encoded), since that byte range can land mid-codepoint.
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const SHELL_HTML: &str = include_str!("shell.html");
/// hls.js 1.5.17 (Apache-2.0, https://github.com/video-dev/hls.js), unmodified, for browsers without native HLS.
const HLS_JS: &str = include_str!("hls.min.js");

#[cfg(test)]
mod tests {
    use super::*;

    /// The router over the repo's example station and an empty catalog: no
    /// socket, no simulation worker.
    fn example_state() -> AppState {
        let station =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/station-samples.yaml");
        AppState {
            catalog: Catalog::open_in_memory().expect("in-memory catalog"),
            pools: PoolState::default(),
            review: ReviewState::new(
                station.clone(),
                PathBuf::from("/nonexistent/catalog.db"),
                None,
            ),
            mcp: None,
            arr: arr::ArrEnv::default(),
            plexdb: None,
            keywords: Default::default(),
            coverage: Default::default(),
            artwork_dir: None,
            options: Options {
                station,
                catalog: PathBuf::from("/nonexistent/catalog.db"),
                plugins_dir: None,
                bind: IpAddr::from([127, 0, 0, 1]),
                port: 0,
                health: HealthSources::default(),
            },
        }
    }

    /// Every tool is one row that names a route the router answers: none falls
    /// through to the "no route:" 404.
    #[test]
    fn every_mcp_tool_resolves_to_a_route_in_dispatch() {
        let mut state = example_state();
        for tool in mcp::TOOLS {
            let args = tool.sample_args();
            let built = mcp::build(tool, &args).unwrap_or_else(|e| panic!("{}: {e}", tool.name));
            let (path, query) = built.target.split_once('?').unwrap_or((&built.target, ""));
            let method = match tool.verb {
                mcp::Verb::Get => Method::Get,
                mcp::Verb::Post => Method::Post,
                mcp::Verb::Delete => Method::Delete,
            };
            let body = built.body.unwrap_or_default();
            if let Reply::Json(_, body) = dispatch(&mut state, &method, path, query, &body) {
                let error = body["error"].as_str().unwrap_or("");
                assert!(!error.starts_with("no route:"), "{}: {error}", tool.name);
            }
        }
    }

    fn get_json(state: &mut AppState, path: &str) -> (u16, Value) {
        match dispatch(state, &Method::Get, path, "", "") {
            Reply::Json(status, body) => (status, body),
            _ => panic!("{path} did not answer JSON"),
        }
    }

    /// An id the catalog lacks is a 404.
    #[test]
    fn every_entry_facet_404s_for_an_unknown_entry() {
        let mut state = example_state();
        for facet in ["arr", "file", "thumb"] {
            let (status, body) = get_json(&mut state, &format!("/api/entries/nope/{facet}"));
            assert_eq!(status, 404, "{facet}: {body}");
        }
    }

    /// `GET /api/audio/{id}` is what `just facts` prints, and `/api/health/audio`
    /// is the Health tab's coverage line: entries the store knows, with and
    /// without facts, counted off the request thread.
    #[test]
    fn audio_facts_are_served_per_entry_and_counted_for_health() {
        use crate::catalog::{Entry, Source};
        use crate::plexdb_ex::{Explorer, fake};
        let mut state = example_state();
        for id in ["a", "b", "c"] {
            state
                .catalog
                .upsert_entry(&Entry::new(id, "movie", id, Source::LocalFs))
                .unwrap();
        }
        // `c` is in the catalog only.
        let mut store = fake::Store::default();
        store.audio("a", json!({"bpm": 120.0}));
        store.audio_null("b");
        let server = fake::serve(store);
        state.plexdb = Some(Explorer::new(&server.url));

        let (status, body) = get_json(&mut state, "/api/audio/a");
        assert_eq!((status, body["facts"]["bpm"].clone()), (200, json!(120.0)));
        let (_, body) = get_json(&mut state, "/api/audio/b");
        assert_eq!(body["analyzed"], json!(false));
        assert_eq!(get_json(&mut state, "/api/audio/nope").0, 404);

        let (_, first) = get_json(&mut state, "/api/health/audio");
        assert_eq!(first["counting"], json!(true), "{first}");
        let started = std::time::Instant::now();
        let body = loop {
            let (_, body) = get_json(&mut state, "/api/health/audio");
            if body["counting"] == json!(false) {
                break body;
            }
            assert!(
                started.elapsed().as_secs() < 10,
                "count never finished: {body}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            (
                body["entries"].clone(),
                body["in_store"].clone(),
                body["with_facts"].clone(),
                body["without_facts"].clone(),
                body["explorer"]["url"].clone(),
            ),
            (json!(3), json!(2), json!(1), json!(1), json!(server.url))
        );

        // An explorer that is unset or unreachable is an error, never "not analyzed".
        state.plexdb = None;
        let (status, body) = get_json(&mut state, "/api/audio/a");
        assert_eq!(status, 503, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("not set"),
            "{body}"
        );
        state.plexdb = Some(Explorer::new("http://127.0.0.1:9"));
        let (status, body) = get_json(&mut state, "/api/audio/a");
        assert_eq!(status, 503, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("cannot read"),
            "{body}"
        );
        assert!(body.get("analyzed").is_none(), "{body}");
    }

    /// `/api/health/renders` reports a queued plan under `queued`, and names
    /// the renderer's dependencies whether or not a queue is configured.
    #[test]
    fn health_renders_lists_jobs_by_state_and_the_dependencies() {
        let mut state = example_state();
        let (status, body) = get_json(&mut state, "/api/health/renders");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["configured"], false);
        let names: Vec<&str> = body["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert!(
            names.iter().any(|n| n.to_lowercase().contains("demucs")),
            "{names:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../etv-render/tests/fixtures/chapter.plan.json");
        let plan =
            etv_render::plan::Plan::parse(&std::fs::read_to_string(fixture).unwrap()).unwrap();
        let queue = etv_render::queue::Queue::new(dir.path().join("queue"));
        let job = queue
            .enqueue(&plan, None, time::OffsetDateTime::now_utc())
            .unwrap();
        state.options.health.renderer = Some(crate::renderer::RendererPaths {
            queue_dir: dir.path().join("queue"),
            cache_dir: dir.path().join("cache"),
            cache_cap_bytes: 1_000_000,
            lead: time::Duration::minutes(120),
        });
        let (status, body) = get_json(&mut state, "/api/health/renders");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["configured"], true);
        assert_eq!(body["counts"]["queued"], 1);
        assert_eq!(body["jobs"]["queued"][0]["id"], job.id);
    }

    /// The Health endpoint over a diag folder: a software argv fails, a
    /// passing block four days old is stale, and an unreachable ETV-next is
    /// named under `upstream` without losing the encoder verdicts.
    #[test]
    fn health_judges_each_channels_newest_argv_block() {
        let mut state = example_state();
        let station =
            config::load_for_inspection(&state.options.station).expect("example station loads");
        let numbers: Vec<i64> = station.channels.iter().map(|c| c.config.number).collect();
        assert!(
            numbers.len() >= 3,
            "the example lineup should have several channels"
        );
        let diag = tempfile::tempdir().unwrap();
        let now = time::OffsetDateTime::now_utc();
        let stamp = |ago: time::Duration| {
            (now - ago)
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        };
        let write = |n: i64, at: String, encoder: &str| {
            std::fs::write(
                diag.path().join(format!("ffmpeg-argv-ch{n}.log")),
                format!(
                    "=== {at} pid=1 channel={n}\nargv_begin\n-c:v\n{encoder}\n-vaapi_device\n/dev/dri/renderD128\nargv_end\n"
                ),
            )
            .unwrap();
        };
        write(numbers[0], stamp(time::Duration::minutes(5)), "libx264");
        write(numbers[1], stamp(time::Duration::days(4)), "h264_vaapi");
        write(numbers[2], stamp(time::Duration::minutes(5)), "h264_vaapi");
        state.options.health = HealthSources {
            diag_dir: Some(diag.path().to_path_buf()),
            etv_next_url: "http://127.0.0.1:1".into(),
            accel: Some("vaapi".into()),
            vaapi_device: Some("/dev/dri/renderD128".into()),
            ..HealthSources::default()
        };
        let (status, body) = get_json(&mut state, "/api/health/channels");
        assert_eq!(status, 200, "{body}");
        let verdict = |n: i64| {
            body["channels"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["channel"] == n)
                .map(|c| c["encoder"]["verdict"].as_str().unwrap().to_string())
                .unwrap()
        };
        assert_eq!(verdict(numbers[0]), "FAIL");
        assert_eq!(verdict(numbers[1]), "STALE");
        assert_eq!(verdict(numbers[2]), "PASS");
        // The first answer does not wait for ETV-next; once the read finishes the
        // error is served from the cache.
        assert_eq!(body["upstream"]["url"], "http://127.0.0.1:1");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (_, body) = get_json(&mut state, "/api/health/channels");
            if body["upstream"]["error"].is_string() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{body}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn lineup_lists_every_channel_in_station_order() {
        let mut state = example_state();
        let station =
            config::load_for_inspection(&state.options.station).expect("example station loads");
        let base = state.options.station.parent().unwrap().to_path_buf();
        let expected = lineup::lineup_keys(&station.lineup, &base);
        assert!(
            expected.len() > 1,
            "the example lineup should have several channels"
        );

        let (status, body) = get_json(&mut state, "/api/lineup");
        assert_eq!(status, 200);
        let keys: Vec<&str> = body["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .map(|c| c["channel"].as_str().expect("channel key"))
            .collect();
        assert_eq!(keys, expected);
    }

    #[test]
    fn a_percent_encoded_key_reaches_its_channel_and_answers_its_real_schedule() {
        let mut state = example_state();
        let station =
            config::load_for_inspection(&state.options.station).expect("example station loads");
        let base = state.options.station.parent().unwrap().to_path_buf();
        let key = lineup::lineup_keys(&station.lineup, &base)
            .into_iter()
            .find(|k| k.contains('/'))
            .expect("the example lineup repeats folder names, so keys are paths");
        let encoded = key.replace('/', "%2F");
        let (status, body) = get_json(&mut state, &format!("/api/channels/{encoded}/review"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["channel"], key.as_str());
        assert_eq!(body["span"]["label"], "real only", "{body}");
    }

    #[test]
    fn the_embedded_hls_script_is_served_from_the_dashboard() {
        let mut state = example_state();
        match dispatch(&mut state, &Method::Get, "/assets/hls.min.js", "", "") {
            Reply::Script(js) => assert!(js.contains("Hls"), "not hls.js"),
            _ => panic!("/assets/hls.min.js did not answer a script"),
        }
    }

    #[test]
    fn a_channel_outside_the_lineup_is_refused() {
        let mut state = example_state();
        let (status, body) = get_json(&mut state, "/api/channels/not-a-channel/review");
        assert_eq!(status, 404);
        assert!(
            body["error"].as_str().unwrap().contains("not-a-channel"),
            "{body}"
        );
    }

    /// A one-channel station on disk: 20 half-hour movies in the catalog, and
    /// one published chunk from local midnight to 01:00 UTC, so the frontier
    /// is a fixed instant.
    struct Fixture {
        dir: tempfile::TempDir,
        state: AppState,
    }

    const FIXTURE_CHANNEL: &str = "number: 1\nname: a\nwindow_days: 1\nroll_interval: \"1h\"\n\
        retention_days: 1\nchunk_hours: 6\nseed: 7\nrule:\n  blocks:\n    - mode: all\n      \
        pools:\n        - name: movies\n          expr: 'item.type == \"movie\"'\n          \
        order: random\n          advance: resume\n      pattern:\n        - pool: movies\n          take: 4\n";

    fn fixture() -> Fixture {
        use crate::catalog::{Entry, EntrySource, Source};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("channels/a")).unwrap();
        std::fs::write(root.join("channels/a/channel.yaml"), FIXTURE_CHANNEL).unwrap();
        std::fs::write(
            root.join("station.yaml"),
            format!(
                "tz: UTC\noutput_base: {out}\nchannels:\n  - channels/a/channel.yaml\ncatalog_path: {cat}\n\
                 normalization:\n  audio:\n    format: aac\n    bitrate_kbps: 192\n    buffer_kbps: 384\n    \
                 channels: 2\n    sample_rate_hz: 48000\n    normalize_loudness: false\n  video:\n    \
                 format: h264\n    bit_depth: 8\n    width: 1280\n    height: 720\n    bitrate_kbps: 2000\n    \
                 buffer_kbps: 4000\n  subtitle:\n    mode: convert\n",
                out = root.join("out").display(),
                cat = root.join("catalog.db").display(),
            ),
        )
        .unwrap();
        let writable = Catalog::open(root.join("catalog.db")).unwrap();
        for n in 0..20 {
            let id = format!("m{n:02}");
            let mut e = Entry::new(&id, "movie", &id, crate::catalog::Source::Plex);
            e.duration_ms = Some(30 * 60 * 1000);
            writable.upsert_entry(&e).unwrap();
            writable
                .add_source(&EntrySource {
                    source: Source::LocalFs,
                    source_id: format!("fs-{id}"),
                    entry_id: id.clone(),
                    playback_path: format!("/media/{id}.mkv"),
                    last_seen: None,
                    missing_since: None,
                    unairable_reason: None,
                })
                .unwrap();
        }
        drop(writable);

        let midnight = crate::tz::local_midnight_at_or_before(
            time::OffsetDateTime::now_utc(),
            crate::tz::parse("UTC").unwrap(),
        );
        let (start, finish) = (midnight, midnight + time::Duration::hours(1));
        let name =
            |t: time::OffsetDateTime| t.format(&ersatztv_playout::playout::DATE_FORMAT).unwrap();
        let out = root.join("out/a");
        std::fs::create_dir_all(&out).unwrap();
        let rfc = |t: time::OffsetDateTime| {
            t.format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        };
        std::fs::write(
            out.join(format!("{}_{}.json", name(start), name(finish))),
            format!(
                r#"{{"version":"https://ersatztv.org/playout/version/0.0.3","items":[
                {{"id":"m00","start":"{}","finish":"{}"}},
                {{"id":"m01","start":"{}","finish":"{}"}}]}}"#,
                rfc(start),
                rfc(start + time::Duration::minutes(30)),
                rfc(start + time::Duration::minutes(30)),
                rfc(finish),
            ),
        )
        .unwrap();

        let station = root.join("station.yaml");
        let catalog_path = root.join("catalog.db");
        let state = AppState {
            catalog: Catalog::open_readonly(&catalog_path).unwrap(),
            pools: PoolState::default(),
            review: ReviewState::new(station.clone(), catalog_path.clone(), None),
            mcp: None,
            arr: arr::ArrEnv::default(),
            plexdb: None,
            keywords: Default::default(),
            coverage: Default::default(),
            artwork_dir: None,
            options: Options {
                station,
                catalog: catalog_path,
                plugins_dir: None,
                bind: IpAddr::from([127, 0, 0, 1]),
                port: 0,
                health: HealthSources::default(),
            },
        };
        state.review.sims.spawn();
        Fixture { dir, state }
    }

    fn review(state: &mut AppState, query: &str) -> (u16, Value) {
        match dispatch(state, &Method::Get, "/api/channels/a/review", query, "") {
            Reply::Json(status, body) => (status, body),
            _ => panic!("review did not answer JSON"),
        }
    }

    /// Asks again until the worker has finished the projection.
    fn projected(state: &mut AppState, query: &str) -> Value {
        for _ in 0..600 {
            let (status, body) = review(state, query);
            if status == 200 {
                return body;
            }
            assert_eq!(status, 202, "{body}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("the projection never finished");
    }

    #[test]
    fn the_schedule_opens_on_the_real_playout_with_no_simulation() {
        let mut f = fixture();
        let (status, body) = review(&mut f.state, "");
        assert_eq!(status, 200, "{body}");
        let airings = body["airings"].as_array().unwrap();
        let ids: Vec<&str> = airings.iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["m00", "m01"]);
        assert!(airings.iter().all(|a| a["projected"] == false));
        assert_eq!(body["span"]["label"], "real only", "{body}");
        assert_eq!(body["projection"], Value::Null);
        let frontier = body["frontier"].as_i64().unwrap();
        assert_eq!(body["span"]["real_until"], frontier);
        assert_eq!(body["span"]["projected_until"], Value::Null);
    }

    #[test]
    fn a_projection_continues_past_the_frontier_and_is_stable_across_catalog_touches() {
        let mut f = fixture();
        let first = projected(&mut f.state, "project=3d");
        let frontier = first["frontier"].as_i64().unwrap();
        let airings = first["airings"].as_array().unwrap();
        let (real, ahead): (Vec<&Value>, Vec<&Value>) =
            airings.iter().partition(|a| a["projected"] == false);
        assert_eq!(real.len(), 2);
        assert!(!ahead.is_empty());
        assert!(
            ahead
                .iter()
                .all(|a| a["start"].as_i64().unwrap() >= frontier)
        );
        assert_eq!(first["span"]["projected_until"], frontier + 3 * 86_400);
        assert_eq!(first["span"]["label"], "real + 3 days projected");
        let key = first["projection"]["key"].as_str().unwrap().to_string();

        // Touching only the catalog file changes no input, so the same
        // projection comes back at once.
        let catalog = std::fs::File::options()
            .write(true)
            .open(f.dir.path().join("catalog.db"))
            .unwrap();
        catalog
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        let (status, again) = review(&mut f.state, "project=3d");
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["projection"]["key"], key);
        assert_eq!(again["airings"], first["airings"]);

        // Editing the channel file changes the key, and the page is told which input.
        let channel = f.dir.path().join("channels/a/channel.yaml");
        let edited = std::fs::read_to_string(&channel)
            .unwrap()
            .replace("take: 4", "take: 3");
        std::fs::write(&channel, edited).unwrap();
        let (status, pending) = review(&mut f.state, "project=3d");
        assert_eq!(status, 202, "{pending}");
        assert_ne!(pending["projection"]["key"], key.as_str());
        let after = projected(&mut f.state, "project=3d");
        assert_eq!(
            after["projection"]["changed"],
            serde_json::json!(["config"])
        );
    }

    /// The fixture channel with an inline overlay naming one script and a
    /// block that fills gaps with one bumper script, both written beside the
    /// channel file.
    fn graphics_fixture() -> Fixture {
        let f = fixture();
        let dir = f.dir.path().join("channels/a");
        let card = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../etv-overlay/fixtures/scripts/text_card.rhai");
        std::fs::copy(card, dir.join("card.rhai")).unwrap();
        std::fs::write(
            dir.join("bumper.rhai"),
            "fn hooks() { [\"bumper\"] }\n\
             fn build(ctx) { let t = timeline(); \
             t.push(segment().black().name(\"x\").flex(3.0, 15.0, 1).looped()); t }\n",
        )
        .unwrap();
        let channel = FIXTURE_CHANNEL
            .replace(
                "rule:\n",
                "overlay:\n  width: 640\n  height: 360\n  framerate: 30\n  graphics:\n    - script: card.rhai\nrule:\n",
            )
            .replace(
                "- mode: all\n",
                "- mode: all\n      align: 30m\n      fill:\n        - script: bumper.rhai\n",
            );
        std::fs::write(dir.join("channel.yaml"), channel).unwrap();
        f
    }

    #[test]
    fn only_a_json_content_type_passes_the_post_check() {
        let refused = |method: &Method, content_type: Option<&str>| match reject_non_json_post(
            method,
            content_type,
        ) {
            Some(Reply::Json(status, body)) => Some((status, body)),
            Some(_) => panic!("refusal was not JSON"),
            None => None,
        };
        for ct in [
            Some("text/plain"),
            Some("application/x-www-form-urlencoded"),
            None,
        ] {
            let (status, body) = refused(&Method::Post, ct).expect("refused");
            assert_eq!(status, 415, "{ct:?}: {body}");
        }
        assert!(refused(&Method::Post, Some("application/json")).is_none());
        assert!(refused(&Method::Post, Some("Application/JSON; charset=utf-8")).is_none());
        assert!(refused(&Method::Get, None).is_none());
    }

    fn post_render(state: &mut AppState, body: Value) -> (u16, Value) {
        match dispatch(
            state,
            &Method::Post,
            "/api/channels/a/graphics/render",
            "",
            &body.to_string(),
        ) {
            Reply::Json(status, body) => (status, body),
            _ => panic!("render did not answer JSON"),
        }
    }

    #[test]
    fn graphics_lists_the_overlay_and_bumper_scripts_the_channel_names() {
        let mut f = graphics_fixture();
        let (status, body) = get_json(&mut f.state, "/api/channels/a/graphics");
        assert_eq!(status, 200, "{body}");
        let dir = f.dir.path().join("channels/a");
        let name = |list: &str| body[list][0]["name"].as_str().unwrap().to_string();
        assert_eq!(name("overlays"), "card.rhai");
        assert_eq!(name("bumpers"), "bumper.rhai");
        assert!(
            body["overlays"][0]["script"]
                .as_str()
                .unwrap()
                .ends_with("channels/a/card.rhai"),
            "{body}"
        );
        assert!(Path::new(body["bumpers"][0]["script"].as_str().unwrap()).starts_with(&dir));
        assert_eq!(body["canvas"], json!({"width": 640, "height": 360}));
    }

    #[test]
    fn a_script_state_is_listed_and_a_bad_sidecar_spoils_only_its_own_row() {
        let mut f = graphics_fixture();
        let dir = f.dir.path().join("channels/a");
        let script = dir.join("card.rhai").display().to_string();
        std::fs::write(
            dir.join("card.states.json"),
            r#"[{"name": "card", "item_elapsed": 1.0}]"#,
        )
        .unwrap();
        let (_, body) = get_json(&mut f.state, "/api/channels/a/graphics");
        assert_eq!(body["overlays"][0]["states"], json!(["card"]), "{body}");

        let (status, body) = post_render(
            &mut f.state,
            json!({"kind": "still", "script": script, "state": "nope"}),
        );
        assert_eq!(status, 400, "{body}");
        let (status, body) = post_render(
            &mut f.state,
            json!({"kind": "clip", "script": script, "state": "card"}),
        );
        assert_eq!(status, 400, "{body}");
        assert!(body["error"].as_str().unwrap().contains("still only"));

        std::fs::write(dir.join("card.states.json"), "{").unwrap();
        let (status, body) = get_json(&mut f.state, "/api/channels/a/graphics");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["overlays"][0]["states"], json!([]));
        assert!(body["overlays"][0]["states_error"].is_string(), "{body}");
        assert_eq!(body["bumpers"][0]["name"], "bumper.rhai");
    }

    #[test]
    fn a_channel_naming_no_scripts_lists_none() {
        let mut f = fixture();
        let (status, body) = get_json(&mut f.state, "/api/channels/a/graphics");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["overlays"], json!([]));
        assert_eq!(body["bumpers"], json!([]));
    }

    #[test]
    fn a_render_of_a_script_the_channel_does_not_name_is_refused() {
        let mut f = graphics_fixture();
        let (status, body) = post_render(
            &mut f.state,
            json!({"kind": "still", "script": "/etc/passwd"}),
        );
        assert_eq!(status, 400, "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("not an overlay script")
        );
        let bumper = f.dir.path().join("channels/a/card.rhai");
        let (status, body) = post_render(
            &mut f.state,
            json!({"kind": "bumper", "script": bumper.display().to_string()}),
        );
        assert_eq!(status, 400, "{body}");
        let (status, _) = post_render(&mut f.state, json!({"kind": "gif", "script": "x"}));
        assert_eq!(status, 400);
        let script = f.dir.path().join("channels/a/bumper.rhai");
        let (status, body) = post_render(
            &mut f.state,
            json!({"kind": "bumper", "script": script.display().to_string(), "gap": "soon"}),
        );
        assert_eq!(status, 400, "{body}");
    }

    #[test]
    fn saving_a_script_asks_for_a_new_render_and_an_unchanged_one_is_served_from_disk() {
        let mut f = graphics_fixture();
        let script = f.dir.path().join("channels/a/card.rhai");
        let ask =
            serde_json::json!({"kind": "still", "script": script.display().to_string(), "at": 2.0});

        let (status, first) = post_render(&mut f.state, ask.clone());
        assert_eq!(status, 202, "{first}");
        let id = first["render"].as_str().unwrap().to_string();

        // The renderer is not built here, so the render fails; wait for that
        // so no worker is still running when the cache entry is written.
        for _ in 0..600 {
            let (_, body) = get_json(&mut f.state, &format!("/api/renders/{id}"));
            if body["state"] == "failed" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // A finished render on disk is a cache hit with no new work.
        let dir = f.state.review.renders.dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.png")), b"png").unwrap();
        std::fs::write(
            dir.join(format!("{id}.json")),
            json!({"kind": "still", "script": "x", "file": format!("{id}.png"),
                   "width": 640, "height": 360, "duration": null, "log": ""})
            .to_string(),
        )
        .unwrap();
        let (status, hit) = post_render(&mut f.state, ask.clone());
        assert_eq!(status, 200, "{hit}");
        assert_eq!(hit["cached"], true);
        assert_eq!(hit["render"], id.as_str());
        let (status, done) = match dispatch(
            &mut f.state,
            &Method::Get,
            &format!("/api/renders/{id}"),
            "",
            "",
        ) {
            Reply::Json(status, body) => (status, body),
            _ => panic!("render did not answer JSON"),
        };
        assert_eq!(status, 200, "{done}");
        assert_eq!(done["state"], "done");
        assert_eq!(done["width"], 640);
        assert_eq!(done["url"], format!("/api/renders/{id}/file"));

        // Saving the script changes a file the render reads: a different render.
        let file = std::fs::File::options().write(true).open(&script).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        let (status, fresh) = post_render(&mut f.state, ask);
        assert_eq!(status, 202, "{fresh}");
        assert_ne!(fresh["render"], id.as_str());
    }

    #[test]
    fn touching_a_file_beside_the_script_changes_the_render_id() {
        let mut f = graphics_fixture();
        let dir = f.dir.path().join("channels/a");
        let script = dir.join("card.rhai");
        let module = dir.join("lib").join("helpers.rhai");
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::write(&module, "fn x() { 1 }").unwrap();
        let ask = json!({"kind": "still", "script": script.display().to_string(), "at": 2.0});
        let (_, first) = post_render(&mut f.state, ask.clone());
        let (_, same) = post_render(&mut f.state, ask.clone());
        assert_eq!(first["render"], same["render"]);

        let file = std::fs::File::options().write(true).open(&module).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        let (_, after) = post_render(&mut f.state, ask);
        assert_ne!(first["render"], after["render"]);
    }

    #[test]
    fn an_unknown_or_path_shaped_render_id_is_a_404() {
        let mut f = graphics_fixture();
        for id in ["still-0000", "..%2Fx"] {
            let (status, body) = get_json(&mut f.state, &format!("/api/renders/{id}"));
            assert_eq!(status, 404, "{body}");
        }
    }

    #[test]
    fn a_project_length_outside_the_choices_is_refused() {
        let mut f = fixture();
        let (status, body) = review(&mut f.state, "project=5d");
        assert_eq!(status, 400, "{body}");
    }

    /// A queued chapter shows up in `/api/channels/{ch}/chapters` with its plan,
    /// joined by its render's stem, and a chapter airing beyond the sidecar's
    /// lead, with no job yet, is waiting.
    #[test]
    fn chapters_list_the_queued_chapter_with_its_plan() {
        use crate::history::{AiringKind, HistoryDb, PlayRecord};
        let mut f = fixture();
        let root = f.dir.path();
        let fixture_plan = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../etv-render/tests/fixtures/chapter.plan.json");
        let plan =
            etv_render::plan::Plan::parse(&std::fs::read_to_string(fixture_plan).unwrap()).unwrap();
        let queue = etv_render::queue::Queue::new(root.join("queue"));
        let air_at = time::OffsetDateTime::now_utc() + time::Duration::minutes(40);
        let job = queue
            .enqueue(&plan, Some(air_at), time::OffsetDateTime::now_utc())
            .unwrap();
        f.state.options.health.renderer = Some(crate::renderer::RendererPaths {
            queue_dir: root.join("queue"),
            cache_dir: root.join("cache"),
            cache_cap_bytes: 1_000_000,
            lead: time::Duration::minutes(120),
        });
        let stem = plan.output.file_stem().unwrap().to_str().unwrap();
        let history = HistoryDb::open(root.join("out/history.db")).unwrap();
        let row = |name: String, start: time::OffsetDateTime| PlayRecord {
            entry_id: name,
            start,
            played_at: time::OffsetDateTime::now_utc(),
            kind: AiringKind::Bumper,
            ..Default::default()
        };
        history
            .record(
                "a",
                &[
                    row(format!("chapter:{stem}|fixture-a|fixture-b"), air_at),
                    row(
                        "chapter:ch1-ab12|fixture-a".into(),
                        air_at + time::Duration::minutes(5),
                    ),
                    row("megamix-idle".into(), air_at + time::Duration::minutes(9)),
                ],
            )
            .unwrap();

        let (status, body) = get_json(&mut f.state, "/api/channels/a/chapters");
        assert_eq!(status, 200, "{body}");
        let chapters = body["chapters"].as_array().unwrap();
        assert_eq!(chapters.len(), 2, "{body}");
        assert_eq!(chapters[0]["state"], "queued");
        assert_eq!(chapters[0]["hooks"], json!(["fixture-a", "fixture-b"]));
        assert_eq!(chapters[0]["plan"]["notes"]["bpm"], json!(120.0));
        assert_eq!(chapters[0]["plan"]["sources"][1]["id"], "fixture-b");
        assert_eq!(chapters[0]["job"], json!(job.id));
        assert_eq!(chapters[1]["state"], "waiting");
        assert_eq!(chapters[1]["plan"], Value::Null);
        assert_eq!(get_json(&mut f.state, "/api/channels/nope/chapters").0, 404);
    }
}
