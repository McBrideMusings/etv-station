//! Channels › Pools: every pool of a channel with its sources, config, taste
//! profile and profile-only ranking, and the **drafts** that let a person
//! try profile edits on a scorer pool without touching `channel.yaml`
//! (etv-station-67jo.2).
//!
//! A pool's ranking is one full `score::pick()` with empty `ctx.recent` and no
//! exploration slots — what the profile alone ranks first. It runs over
//! `score::{ScoreCache, pick}`, the real scoring path (ADR-0020), with the
//! pool's own deployed plugin (or its namesake in [`Options::plugins_dir`]),
//! its real `sources:`, `config:` and capabilities. Scoring a pool
//! runs its plugin with the `exec`/`http` calls it is granted, exactly as a
//! generation would.
//!
//! A draft is a set of profile edits for one channel, held in this process's
//! memory under an id the page keeps in its URL (`?draft=`). Every request
//! names its draft; nothing is global, so two drafts on one channel never see
//! each other's edits. A draft carries the Plex account it scores for. The
//! server keeps at most [`MAX_DRAFTS`] and drops one idle for [`DRAFT_IDLE`];
//! when full, the least recently used goes. A draft that expired answers 404.
//!
//! Each pool's ranking with no draft is its baseline, cached per channel,
//! pool and account until the channel file or the plugin changes. A draft's
//! ranking reports each item's movement against that baseline (`was`,
//! `movement`: places moved up, negative when it fell, null when the
//! baseline's ranking did not hold it).
//!
//! Scoring is synchronous: a request that ranks a pool holds the server's one
//! thread for the length of one `pick()` (10-22s on the real catalog; run a
//! release build). The page shows its own pending state meanwhile.
//!
//! Nothing here writes a file. "Copy profile YAML" returns the edited profile
//! as it would read in `channel.yaml`; the person pastes it in.
//!
//! A scorer reaches plex-db-ex itself over `ctx.http` (`{{PLEXDB_EX_URL}}`);
//! a profile's `keyword:` entries resolve against [`AppState::plexdb`].

use super::lineup::{has_scorer, lineup_keys};
use super::*;
use crate::catalog::ingest::plex::{PlexEnv, fetch_accounts};
use std::time::{Duration, Instant, SystemTime};

/// Drafts the server keeps at once.
const MAX_DRAFTS: usize = 8;
/// Cached baselines kept before the cache is emptied.
const MAX_BASELINES: usize = 64;
/// How long a draft may sit untouched before it is dropped.
const DRAFT_IDLE: Duration = Duration::from_secs(60 * 60);
/// How many of a pool's ranked items the response carries — a movies pool
/// ranks the whole library, and each item costs a catalog lookup. The total is
/// `ranking_count`.
const RANKING_SHOWN: usize = 300;
/// The `target_count` of the one full `pick()` behind a ranking.
const RANKED_ITEMS: usize = 300;

type Answer = Result<(u16, Value), String>;

fn not_found(message: String) -> Answer {
    Ok((404, json!({ "error": message })))
}

/// A set of profile edits for one channel.
struct Draft {
    channel: String,
    account_id: Option<i64>,
    /// Each edited pool's inline `profile:` as the draft has it, keyed by pool
    /// name. A pool the draft has not touched is absent and ranks as deployed.
    profiles: HashMap<String, Vec<ProfileEntry>>,
    edits: usize,
    touched: Instant,
}

#[derive(Default)]
struct Drafts {
    live: HashMap<String, Draft>,
    serial: u64,
}

impl Drafts {
    fn expire(&mut self) {
        let now = Instant::now();
        self.live
            .retain(|_, d| now.duration_since(d.touched) < DRAFT_IDLE);
    }

    fn open(&mut self, channel: &str, account_id: Option<i64>) -> String {
        self.expire();
        while self.live.len() >= MAX_DRAFTS {
            let Some(oldest) = self
                .live
                .iter()
                .min_by_key(|(_, d)| d.touched)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            tracing::info!(event = "ui.draft.evict", draft = %oldest, "draft evicted: the server holds {MAX_DRAFTS}");
            self.live.remove(&oldest);
        }
        self.serial += 1;
        let secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let id = format!("d{secs:x}-{}", self.serial);
        self.live.insert(
            id.clone(),
            Draft {
                channel: channel.to_string(),
                account_id,
                profiles: HashMap::new(),
                edits: 0,
                touched: Instant::now(),
            },
        );
        id
    }

    /// The draft `id` on `channel`, marked as used. A draft that expired, was
    /// discarded, or belongs to another channel is not found.
    fn touch(&mut self, channel: &str, id: &str) -> Result<&mut Draft, String> {
        self.expire();
        match self.live.get_mut(id) {
            Some(d) if d.channel == channel => {
                d.touched = Instant::now();
                Ok(d)
            }
            _ => Err(format!(
                "no draft {id:?} on channel {channel:?} (it expired, was discarded, or the server restarted)"
            )),
        }
    }
}

/// A pool's ranking with no draft: cached until the channel file or the
/// plugin script changes.
pub(super) struct Baseline {
    stamp: (SystemTime, SystemTime),
    /// Each ranked item's 1-based place, for every item of the full ranking.
    pub(super) places: HashMap<String, usize>,
    ranking: Vec<Value>,
    pub(super) count: usize,
    profile: Value,
}

type BaselineKey = (String, String, Option<i64>);

/// What the Pools endpoints keep between requests.
#[derive(Default)]
pub(super) struct PoolState {
    drafts: Drafts,
    baselines: HashMap<BaselineKey, Arc<Baseline>>,
    /// A pool's resolved `exclude`/`require` profile entries (each a catalog or explorer
    /// lookup of thousands of ids), kept until the channel file changes: `(channel, pool)`.
    /// The ids a pool's sources select, by source expression: evaluating one over the catalog
    /// takes ~0.3 s, and a station has hundreds of pools. Kept ten minutes (the catalog refreshes).
    pub(super) id_sets: HashMap<String, (Instant, Arc<HashSet<String>>)>,
    pub(super) resolved: HashMap<(String, String), (SystemTime, Arc<crate::profile::ResolvedProfile>)>,
    /// A channel's default Plex account, once resolved (Tautulli is asked once).
    accounts: HashMap<String, (SystemTime, Option<i64>)>,
}

impl PoolState {
    pub(super) fn draft_count(&self) -> usize {
        self.drafts.live.len()
    }
}

/// A working copy of a real pool's config — everything but `profile` stays
/// exactly what the channel author wrote. `Pool` derives `Deserialize` +
/// `Serialize` but not `Clone`, so a JSON round trip stands in.
fn clone_pool(pool: &Pool) -> Result<Pool, String> {
    let value = serde_json::to_value(pool).map_err(|e| format!("clone pool: {e}"))?;
    serde_json::from_value(value).map_err(|e| format!("clone pool: {e}"))
}

/// How many lineup channels have a plugin-backed pattern pool (what a draft
/// can edit): `/api/health`'s `tunable_channels`.
pub(super) fn scored_channel_count(station_path: &Path) -> Result<usize, String> {
    let station = config::load_for_inspection(station_path)
        .map_err(|e| format!("load {}: {e}", station_path.display()))?;
    Ok(station
        .channels
        .iter()
        .filter(|c| has_scorer(&c.config))
        .count())
}

/// A lineup channel, loaded.
pub(super) struct Located {
    pub(super) config_path: PathBuf,
    pub(super) dir: PathBuf,
    pub(super) channel: config::ChannelConfig,
    /// The station's IANA time zone: the clock the channel's schedules are read in.
    tz: String,
}

pub(super) enum Lookup {
    Ready(Box<Located>),
    /// In the lineup, but its config fails to load.
    Broken {
        config_path: PathBuf,
        reason: String,
    },
    /// Not in the lineup.
    Missing(String),
}

/// The channel the lineup key `key` names. Only a lineup channel is ever
/// read: the key comes from the browser and the server has no auth of its own.
pub(super) fn locate(state: &AppState, key: &str) -> Result<Lookup, String> {
    let path = &state.options.station;
    let station =
        config::load_for_inspection(path).map_err(|e| format!("load {}: {e}", path.display()))?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let keys = lineup_keys(&station.lineup, &base);
    let Some(position) = keys.iter().position(|k| k == key) else {
        return Ok(Lookup::Missing(format!(
            "no channel {key:?} in {}",
            path.display()
        )));
    };
    let config_path = station.lineup[position].clone();
    if let Some(dropped) = station
        .dropped
        .iter()
        .find(|d| d.config_path == config_path)
    {
        return Ok(Lookup::Broken {
            config_path,
            reason: dropped.reason.to_string(),
        });
    }
    match config::read_channel(&config_path) {
        Ok(channel) => Ok(Lookup::Ready(Box::new(Located {
            dir: config_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
            config_path,
            channel,
            tz: station.station.tz.clone(),
        }))),
        Err(e) => Ok(Lookup::Broken {
            config_path,
            reason: e.to_string(),
        }),
    }
}

/// `locate` for the endpoints that need a loaded channel: a missing one is
/// the 404 to return, a broken one an error.
fn require(state: &AppState, key: &str) -> Result<Result<Located, (u16, String)>, String> {
    Ok(match locate(state, key)? {
        Lookup::Ready(l) => Ok(*l),
        Lookup::Missing(m) => Err((404, m)),
        Lookup::Broken { reason, .. } => {
            Err((400, format!("channel {key:?} fails to load: {reason}")))
        }
    })
}

/// Every pool of the channel, in block order.
pub(super) fn pools_of(channel: &config::ChannelConfig) -> Vec<&Pool> {
    let mut seen = HashSet::new();
    channel
        .rule
        .all_blocks()
        .flat_map(|b| b.pools.iter())
        .filter(|p| seen.insert(p.name.as_str()))
        .collect()
}

/// The Plex account a channel's scorer reads history for: none for
/// `taste_scope: all_users`, else the one Plex account its single user names.
pub(super) fn channel_account_id(channel: &config::ChannelConfig) -> Result<Option<i64>, String> {
    match channel.account_scope() {
        AccountScope::AllUsers => Ok(None),
        scope @ AccountScope::User(_) => {
            let env = PlexEnv::from_env().ok_or_else(|| {
                "scoring.taste_scope is single_user, but PLEX_URL/PLEX_TOKEN \
                 aren't set (source .env)"
                    .to_string()
            })?;
            let accounts = fetch_accounts(&env)
                .map_err(|e| format!("fetching plex accounts to resolve scoring.user: {e}"))?;
            crate::account::resolve(&scope, &accounts)
        }
    }
}

pub(super) fn default_account(state: &mut AppState, key: &str, loc: &Located) -> Result<Option<i64>, String> {
    let stamp = mtime(&loc.config_path);
    if let Some((at, id)) = state.pools.accounts.get(key)
        && *at == stamp
    {
        return Ok(*id);
    }
    let id = channel_account_id(&loc.channel)?;
    state.pools.accounts.insert(key.to_string(), (stamp, id));
    Ok(id)
}

/// A scorer pool, ready to rank: a working copy, and the plugin script it
/// scores against.
pub(super) struct Scorer {
    pub(super) pool: Pool,
    pub(super) plugin_path: PathBuf,
    pub(super) sources_effective: Option<Vec<(String, String)>>,
}

/// Resolve which plugin script to score against (the pool's deployed one, or
/// its namesake in [`Options::plugins_dir`]), and clone the pool so profile
/// edits never touch the real `channel.yaml`.
pub(super) fn build_scorer(state: &AppState, channel_dir: &Path, pool: &Pool) -> Result<Scorer, String> {
    let plugin = pool
        .plugin
        .as_ref()
        .ok_or_else(|| format!("pool {:?} has no `plugin:`", pool.name))?;
    let deployed_path = if plugin.is_absolute() {
        plugin.clone()
    } else {
        channel_dir.join(plugin)
    };
    let plugin_path = match &state.options.plugins_dir {
        Some(dir) => {
            let basename = deployed_path.file_name().ok_or_else(|| {
                format!("plugin path {} has no file name", deployed_path.display())
            })?;
            dir.join(basename)
        }
        None => deployed_path.clone(),
    };
    if !plugin_path.is_file() {
        return Err(format!(
            "plugin script not found at {} (deployed copy is {})",
            plugin_path.display(),
            deployed_path.display()
        ));
    }
    let owned = clone_pool(pool)?;
    let sources_effective =
        crate::score::effective_sources(&plugin_path, owned.sources.as_ref()).ok();
    Ok(Scorer {
        pool: owned,
        plugin_path,
        sources_effective,
    })
}

struct Ranked {
    full: Vec<PickedItem>,
    profile: Value,
}

/// One full-pool `pick()` against the pool's real `sources:`, the profile the
/// scorer's working copy holds, and its real capabilities.
/// A fresh [`ScoreCache`] each time: it keys a resolved profile by pool name
/// alone, so one shared across channels would answer one channel's "movies"
/// with another's.
fn rank(
    catalog: &Catalog,
    explorer: Option<&crate::plexdb_ex::Explorer>,
    scorer: &Scorer,
    channel_dir: &Path,
    account_id: Option<i64>,
) -> Result<Ranked, String> {
    let mut cache = ScoreCache::default();
    cache.explorer = explorer.cloned();
    cache
        .prepare_pool(catalog, &scorer.pool, &scorer.plugin_path, channel_dir)
        .map_err(|e| format!("prepare: {e}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut config = scorer.pool.config.clone().unwrap_or_else(|| json!({}));
    if let Some(obj) = config.as_object_mut() {
        obj.insert("exploration_fraction".to_string(), json!(0.0));
    }
    let inputs = ScoreInputs {
        target_count: RANKED_ITEMS,
        now,
        account_id,
        ..Default::default()
    };
    let grant = GrantedCapabilities::from_names(&scorer.pool.capabilities);
    let full = crate::score::pick(
        &cache,
        &scorer.plugin_path,
        scorer.pool.sources.as_ref(),
        &inputs,
        crate::variety::Dice::fixed(0),
        &scorer.pool.name,
        Some(&config),
        grant,
    )
    .map_err(|e| format!("pick: {e}"))?;
    Ok(Ranked {
        full,
        profile: profile_json(&cache, &scorer.pool.name),
    })
}

/// The first [`RANKING_SHOWN`] items of a ranking, each with the audit record
/// `score::pick` attached and its place. Against a baseline each also carries
/// `was` (its baseline place, null when the baseline lacked it) and
/// `movement` (places moved up; negative when it fell).
fn ranking_json(
    catalog: &Catalog,
    full: &[PickedItem],
    against: Option<&HashMap<String, usize>>,
) -> Vec<Value> {
    full.iter()
        .take(RANKING_SHOWN)
        .enumerate()
        .map(|(i, item)| {
            let entry = catalog.entry(&item.id).ok().flatten();
            let mut v = picked_item_json(catalog, &item.id, item.metadata.as_ref(), entry.as_ref());
            if let Some(obj) = v.as_object_mut() {
                let place = i + 1;
                obj.insert("rank".to_string(), json!(place));
                if let Some(places) = against {
                    let was = places.get(&item.id).copied();
                    obj.insert("was".to_string(), json!(was));
                    obj.insert(
                        "movement".to_string(),
                        json!(was.map(|w| w as i64 - place as i64)),
                    );
                }
            }
            v
        })
        .collect()
}

/// An `expr` or `groups` pool's members, from the catalog query generation
/// runs, with a field `order:` applied: every member, grouped by show in the
/// order each show first appears, plus the total count and runtime. A member
/// with no show is a group of its own (`show: null`). `order: random` is left
/// in catalog order (`order_random`), since its shuffle is reseeded every
/// period.
fn members(
    catalog: &Catalog,
    pool: &Pool,
    groups: &[config::ShowGroup],
) -> Result<serde_json::Map<String, Value>, String> {
    let mut ids = crate::pattern::unscored_pool_ids(catalog, pool, groups)?;
    let random = matches!(pool.order, Some(config::Order::Random));
    if let Some(order) = pool.order.as_ref().filter(|_| !random) {
        ids = catalog
            .resolve_order(&ids, order, 0)
            .map_err(|e| e.to_string())?;
    }
    let entries = catalog.entries_for(&ids).map_err(|e| e.to_string())?;
    let member_groups = group_members(ids.iter().map(|id| (id.as_str(), entries.get(id))));
    let total_ms: i64 = ids
        .iter()
        .filter_map(|id| entries.get(id))
        .map(|e| e.duration_ms.unwrap_or(0))
        .sum();
    let mut out = serde_json::Map::new();
    out.insert("member_groups".to_string(), json!(member_groups));
    out.insert("member_count".to_string(), json!(ids.len()));
    out.insert("member_runtime_ms".to_string(), json!(total_ms));
    out.insert("order_random".to_string(), json!(random));
    Ok(out)
}

/// `members` in pool order, grouped: one `{show, count, runtime_ms, items}`
/// per show, placed where the show first appears and holding every one of its
/// members in pool order, and one `{show: null, count: 1, …}` per member with
/// no show. An id with no catalog entry is a showless `<unknown>` item.
fn group_members<'a>(
    members: impl Iterator<Item = (&'a str, Option<&'a CatalogEntry>)>,
) -> Vec<Value> {
    // (show, runtime_ms, items), in first-appearance order.
    let mut groups: Vec<(Option<String>, i64, Vec<Value>)> = Vec::new();
    for (id, entry) in members {
        let ms = entry.and_then(|e| e.duration_ms).unwrap_or(0);
        let item = json!({
            "id": id,
            "kind": entry.map(|e| e.kind.as_str()),
            "title": entry.map_or("<unknown>", |e| e.title.as_str()),
            "year": entry.and_then(|e| e.year),
            "show": entry.and_then(|e| e.show.as_deref()),
            "season": entry.and_then(|e| e.season),
            "episode": entry.and_then(|e| e.episode),
            "duration_ms": entry.and_then(|e| e.duration_ms),
        });
        let show = entry.and_then(|e| e.show.clone());
        match show
            .as_ref()
            .and_then(|s| groups.iter_mut().find(|g| g.0.as_ref() == Some(s)))
        {
            Some(group) => {
                group.1 += ms;
                group.2.push(item);
            }
            None => groups.push((show, ms, vec![item])),
        }
    }
    groups
        .into_iter()
        .map(|(show, ms, items)| {
            json!({ "show": show, "count": items.len(), "runtime_ms": ms, "items": items })
        })
        .collect()
}

pub(super) fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The pool's ranking with its deployed profile, from the cache when the
/// channel file and plugin are unchanged since it was ranked.
pub(super) fn baseline(
    state: &mut AppState,
    key: &str,
    loc: &Located,
    scorer: &Scorer,
    account_id: Option<i64>,
) -> Result<Arc<Baseline>, String> {
    let stamp = (mtime(&loc.config_path), mtime(&scorer.plugin_path));
    let cache_key = (key.to_string(), scorer.pool.name.clone(), account_id);
    if let Some(b) = state.pools.baselines.get(&cache_key)
        && b.stamp == stamp
    {
        return Ok(Arc::clone(b));
    }
    let began = Instant::now();
    let ranked = rank(
        &state.catalog,
        state.plexdb.as_ref(),
        scorer,
        &loc.dir,
        account_id,
    )?;
    let places = ranked
        .full
        .iter()
        .enumerate()
        .map(|(i, item)| (item.id.clone(), i + 1))
        .collect();
    let built = Arc::new(Baseline {
        stamp,
        places,
        ranking: ranking_json(&state.catalog, &ranked.full, None),
        count: ranked.full.len(),
        profile: ranked.profile,
    });
    tracing::info!(
        event = "ui.pools.baseline",
        channel = key,
        pool = %scorer.pool.name,
        account_id,
        ranked = built.count,
        ms = began.elapsed().as_millis() as u64,
        "pool ranked with its deployed profile"
    );
    // The account comes from the client, so the cache is bounded.
    if state.pools.baselines.len() >= MAX_BASELINES {
        state.pools.baselines.clear();
    }
    state.pools.baselines.insert(cache_key, Arc::clone(&built));
    Ok(built)
}

/// The inline `profile:` entries as they would read pasted into the pool's
/// `channel.yaml`. These files carry hand-written prose comments that a
/// round-tripped rewrite would destroy, so the tool never edits the file;
/// the person pastes this in by hand. Empty when the profile has no entries
/// (the real file omits the key).
pub(super) fn profile_yaml(entries: &[ProfileEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let list = serde_norway::to_string(entries).unwrap_or_default();
    let indented = list
        .lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("profile:\n{indented}\n")
}

/// One pool as the Pools page shows it: its sources, config, profile and
/// ranking. `edited` is the draft's profile for this pool, when it has one.
/// A pool that cannot be scored still carries its real sources and config
/// with an `error`, so one failing pool never blanks the page.
fn pool_body(
    state: &mut AppState,
    key: &str,
    loc: &Located,
    pool: &Pool,
    account: &Result<Option<i64>, String>,
    edited: Option<&Vec<ProfileEntry>>,
    with_ranking: bool,
) -> Value {
    let mut body = json!({
        "ranked": with_ranking,
        "name": pool.name,
        "scored": pool.plugin.is_some(),
        "config": pool.config.clone().unwrap_or_else(|| json!({})),
        "config_authored": pool.config.is_some(),
        "profile": { "entries": [], "ignore_keywords": [], "exclusions": [] },
        "profile_yaml": "",
        "edited": false,
        "ranking": [],
        "ranking_count": 0,
    });
    let obj = body.as_object_mut().expect("json object");
    // Ranking runs the pool's plugin over the catalog (seconds each), so only a pool the request names is ranked.
    if !with_ranking {
        // The page opens an edited pool on load, so it must know which pools the draft changed.
        obj.insert("edited".to_string(), json!(edited.is_some()));
        return body;
    }

    if pool.plugin.is_none() {
        let sources = match (&pool.expr, pool.groups.is_empty()) {
            (Some(expr), _) => json!({ "expr": expr }),
            (None, false) => json!({ "groups": pool.groups }),
            (None, true) => Value::Null,
        };
        obj.insert("sources".to_string(), sources);
        match members(&state.catalog, pool, &loc.channel.groups) {
            Ok(m) => obj.extend(m),
            Err(e) => {
                obj.insert("error".to_string(), json!(e));
            }
        }
        return body;
    }

    let outcome = (|| -> Result<(), String> {
        let account_id = account.clone()?;
        let mut scorer = build_scorer(state, &loc.dir, pool)?;
        obj.insert(
            "plugin".to_string(),
            json!(scorer.plugin_path.display().to_string()),
        );
        obj.insert(
            "sources_authored".to_string(),
            json!(pool.sources.is_some()),
        );
        obj.insert(
            "sources".to_string(),
            scorer
                .sources_effective
                .clone()
                .map(|pairs| Value::Object(pairs.into_iter().map(|(k, v)| (k, json!(v))).collect()))
                .unwrap_or(Value::Null),
        );
        let base = baseline(state, key, loc, &scorer, account_id)?;
        match edited {
            None => {
                obj.insert("profile".to_string(), base.profile.clone());
                obj.insert(
                    "profile_yaml".to_string(),
                    json!(profile_yaml(&pool.profile)),
                );
                obj.insert("ranking".to_string(), json!(base.ranking));
                obj.insert("ranking_count".to_string(), json!(base.count));
            }
            Some(entries) => {
                scorer.pool.profile = entries.clone();
                obj.insert("edited".to_string(), json!(true));
                obj.insert("profile_yaml".to_string(), json!(profile_yaml(entries)));
                let began = Instant::now();
                let ranked = rank(
                    &state.catalog,
                    state.plexdb.as_ref(),
                    &scorer,
                    &loc.dir,
                    account_id,
                )?;
                obj.insert("profile".to_string(), ranked.profile);
                obj.insert(
                    "ranking".to_string(),
                    json!(ranking_json(
                        &state.catalog,
                        &ranked.full,
                        Some(&base.places)
                    )),
                );
                obj.insert("ranking_count".to_string(), json!(ranked.full.len()));
                tracing::info!(
                    event = "ui.pools.draft_ranked",
                    channel = key,
                    pool = %pool.name,
                    ms = began.elapsed().as_millis() as u64,
                    "pool ranked with a draft's profile"
                );
            }
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        tracing::warn!(event = "ui.pools.error", channel = key, pool = %pool.name, error = %e, "pool could not be ranked");
        // `obj` still borrows `body`, so the error goes in through a fresh borrow.
        if let Some(obj) = body.as_object_mut() {
            obj.insert("error".to_string(), json!(e));
        }
    }
    body
}

/// Every pool of a channel, with `draft`'s edits applied when one is named.
fn pools_response(
    state: &mut AppState,
    key: &str,
    loc: &Located,
    draft: Option<&str>,
    ranked: &[String],
) -> Answer {
    let (account, edits, profiles, account_id) = match draft {
        Some(id) => match state.pools.drafts.touch(key, id) {
            Ok(d) => (Ok(d.account_id), d.edits, d.profiles.clone(), d.account_id),
            Err(e) => return not_found(e),
        },
        None => {
            let account = default_account(state, key, loc);
            let id = account.clone().ok().flatten();
            (account, 0, HashMap::new(), id)
        }
    };
    let mut pools = serde_json::Map::new();
    let mut order = Vec::new();
    for pool in pools_of(&loc.channel) {
        let with_ranking = ranked.contains(&pool.name);
        let body = pool_body(
            state,
            key,
            loc,
            pool,
            &account,
            profiles.get(&pool.name),
            with_ranking,
        );
        order.push(pool.name.clone());
        pools.insert(pool.name.clone(), body);
    }
    Ok((
        200,
        json!({
            "channel": key,
            "config_path": loc.config_path.display().to_string(),
            "account_id": account_id,
            "draft": draft.map(|id| json!({ "id": id, "edits": edits })),
            "order": order,
            "pools": pools,
            "schedules": schedules_json(loc),
        }),
    ))
}

/// The channel's schedules, highest priority first, each hour range with the pools its slot draws from,
/// and which schedule and slot are on air now in the station's time zone. `anytime` lists the pools of the
/// `rule.blocks` that air when no schedule claims the instant.
pub(super) fn schedules_json(loc: &Located) -> Value {
    let rule = &loc.channel.rule;
    let names = |block: &crate::config::BlockInclude| -> Vec<String> {
        let mut out: Vec<String> = block.pools.iter().map(|p| p.name.clone()).collect();
        for member in &block.slots {
            if let Some(m) = rule.slots.get(member) {
                out.extend(m.pools.iter().map(|p| p.name.clone()));
            }
        }
        let mut seen = HashSet::new();
        out.retain(|n| seen.insert(n.clone()));
        out
    };
    let on_air = crate::tz::parse(&loc.tz).ok().and_then(|tz| {
        crate::calendar::Calendar::new(rule, tz)
            .map(|c| c.on_air(time::OffsetDateTime::now_utc()))
    });
    let (now_schedule, now_slot) = match on_air {
        Some(crate::calendar::OnAir::Slot { schedule, slot, .. }) => {
            (Some(schedule.to_string()), Some(slot.to_string()))
        }
        _ => (None, None),
    };
    let mut ordered: Vec<&crate::config::Schedule> = rule.schedules.iter().collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.rank()));
    let schedules: Vec<Value> = ordered
        .iter()
        .map(|s| {
            let hours: Vec<Value> = s
                .hours
                .iter()
                .map(|(range, slot)| {
                    json!({
                        "range": String::from(*range),
                        "slot": slot,
                        "pools": rule.slots.get(slot).map(&names).unwrap_or_default(),
                        "now": now_schedule.as_deref() == Some(s.name.as_str())
                            && now_slot.as_deref() == Some(slot.as_str()),
                    })
                })
                .collect();
            json!({
                "name": s.name,
                "dates": s.dates,
                "weekdays": s.weekdays,
                "hours": hours,
                "now": now_schedule.as_deref() == Some(s.name.as_str()),
            })
        })
        .collect();
    let mut anytime: Vec<String> = rule.blocks.iter().flat_map(&names).collect();
    let mut seen = HashSet::new();
    anytime.retain(|n| seen.insert(n.clone()));
    json!({
        "list": schedules,
        "anytime": anytime,
        "anytime_now": on_air.is_some() && now_schedule.is_none(),
    })
}

/// The draft `id`'s edits on `key`, for a projection. Marks the draft used.
pub(super) fn draft_edits(
    state: &mut AppState,
    key: &str,
    id: &str,
) -> Result<super::projection::DraftEdits, String> {
    let d = state.pools.drafts.touch(key, id)?;
    let profiles = d
        .profiles
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let account_id = d.account_id;
    // An account that cannot be resolved differs from any chosen one, so the
    // draft still scores for the account it names.
    let channel_account_id = match require(state, key)? {
        Ok(loc) => default_account(state, key, &loc).ok().flatten(),
        Err(_) => None,
    };
    Ok(super::projection::DraftEdits {
        profiles,
        account_id,
        channel_account_id,
    })
}

/// `GET /api/channels/{ch}/pools?draft=&pool=a,b` — `pool` names the pools to rank; the others come back unranked.
pub(super) fn api_pools(state: &mut AppState, key: &str, query: &str) -> Answer {
    let params = parse_query(query);
    let draft = params.get("draft").filter(|d| !d.is_empty()).cloned();
    let loc = match locate(state, key)? {
        Lookup::Ready(l) => *l,
        Lookup::Missing(m) => return not_found(m),
        Lookup::Broken {
            config_path,
            reason,
        } => {
            return Ok((
                200,
                json!({
                    "channel": key,
                    "config_path": config_path.display().to_string(),
                    "load_error": reason,
                }),
            ));
        }
    };
    let ranked: Vec<String> = params
        .get("pool")
        .map(|p| p.split(',').filter(|n| !n.is_empty()).map(str::to_string).collect())
        .unwrap_or_default();
    pools_response(state, key, &loc, draft.as_deref(), &ranked)
}

/// `POST /api/channels/{ch}/drafts` `{account?}` → `{draft}`
pub(super) fn api_draft_open(state: &mut AppState, key: &str, body: &str) -> Answer {
    #[derive(serde::Deserialize, Default)]
    struct Request {
        #[serde(default)]
        account: Option<i64>,
    }
    let req: Request = if body.trim().is_empty() {
        Request::default()
    } else {
        serde_json::from_str(body).map_err(|e| format!("bad request body: {e}"))?
    };
    let loc = match require(state, key)? {
        Ok(l) => l,
        Err((404, m)) => return not_found(m),
        Err((_, m)) => return Err(m),
    };
    if !pools_of(&loc.channel).iter().any(|p| p.plugin.is_some()) {
        return Err(format!("channel {key:?} has no plugin-scored pool to edit"));
    }
    let account_id = match req.account {
        Some(id) => Some(id),
        None => default_account(state, key, &loc)?,
    };
    let id = state.pools.drafts.open(key, account_id);
    tracing::info!(event = "ui.draft.open", draft = %id, channel = key, account_id, "draft opened");
    Ok((
        200,
        json!({ "draft": id, "channel": key, "account_id": account_id }),
    ))
}

/// A draft's edited profile for one pool: `Err` when the draft is gone,
/// `Ok(None)` when it has no edits to that pool.
pub(super) fn draft_profile(
    state: &mut AppState,
    key: &str,
    id: &str,
    pool: &str,
) -> Result<Option<Vec<ProfileEntry>>, String> {
    Ok(state.pools.drafts.touch(key, id)?.profiles.get(pool).cloned())
}

/// Forget a draft's edits to one pool, once they are saved to the channel.
pub(super) fn drop_draft_profile(state: &mut AppState, key: &str, id: &str, pool: &str) {
    if let Ok(d) = state.pools.drafts.touch(key, id) {
        d.profiles.remove(pool);
    }
}

/// `POST /api/channels/{ch}/drafts/{draft}/edits` `{op, pool, entry}`
///
/// `entry` is the profile entry to `add` (the same keys a `profile:` entry
/// has in `channel.yaml`: one reference key and a `weight`), or `{index,
/// weight}` for `update`, or `{index}` for `remove`, where `index` is the
/// entry's place in the pool's inline `profile:` list.
pub(super) fn api_draft_edit(state: &mut AppState, key: &str, id: &str, body: &str) -> Answer {
    #[derive(serde::Deserialize)]
    struct Request {
        op: String,
        pool: String,
        #[serde(default)]
        entry: Value,
    }
    let req: Request = serde_json::from_str(body).map_err(|e| format!("bad request body: {e}"))?;
    let loc = match require(state, key)? {
        Ok(l) => l,
        Err((404, m)) => return not_found(m),
        Err((_, m)) => return Err(m),
    };
    let Some(pool) = pools_of(&loc.channel)
        .into_iter()
        .find(|p| p.name == req.pool)
    else {
        return Err(format!("no pool named {:?} in channel {key:?}", req.pool));
    };
    if pool.plugin.is_none() {
        return Err(format!(
            "pool {:?} is not scored by a plugin, so it has no profile to edit",
            req.pool
        ));
    }
    let mut profile = match state.pools.drafts.touch(key, id) {
        Ok(d) => d
            .profiles
            .get(&req.pool)
            .cloned()
            .unwrap_or_else(|| pool.profile.clone()),
        Err(e) => return not_found(e),
    };
    apply_edit(&mut profile, &req.op, &req.entry)?;
    let draft = state
        .pools
        .drafts
        .touch(key, id)
        .expect("touched just above");
    draft.profiles.insert(req.pool.clone(), profile);
    draft.edits += 1;
    let edits = draft.edits;

    let response = pools_response(state, key, &loc, Some(id), std::slice::from_ref(&req.pool))?;
    let top: Vec<String> = response.1["pools"][&req.pool]["ranking"]
        .as_array()
        .map(|r| {
            r.iter()
                .take(5)
                .map(|item| {
                    format!(
                        "{}. {}",
                        item["rank"],
                        item["title"].as_str().unwrap_or("?")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    tracing::info!(
        event = "ui.draft.edit",
        draft = id,
        channel = key,
        pool = %req.pool,
        op = %req.op,
        entry = %req.entry,
        edits,
        top_ranks = ?top,
        "draft edited"
    );
    Ok(response)
}

pub(super) fn apply_edit(
    profile: &mut Vec<ProfileEntry>,
    op: &str,
    entry: &Value,
) -> Result<(), String> {
    let index = || -> Result<usize, String> {
        let i = entry
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| "entry needs an `index`".to_string())? as usize;
        if i >= profile.len() {
            return Err(format!("no profile entry at index {i}"));
        }
        Ok(i)
    };
    match op {
        "add" => {
            let added: ProfileEntry = serde_json::from_value(entry.clone())
                .map_err(|e| format!("bad profile entry: {e}"))?;
            // The check `profile::load` runs at config load, so a bad entry
            // fails here with the message a channel author would see.
            crate::profile::check(&added).map_err(|e| format!("profile entry {e}"))?;
            profile.push(added);
        }
        "update" => {
            let i = index()?;
            let weight = entry
                .get("weight")
                .and_then(Value::as_f64)
                .ok_or_else(|| "entry needs a numeric `weight`".to_string())?;
            if !weight.is_finite() || weight == 0.0 {
                return Err("weight must be finite and nonzero".to_string());
            }
            profile[i].weight = Some(weight);
        }
        "remove" => {
            let i = index()?;
            profile.remove(i);
        }
        other => {
            return Err(format!(
                "unknown op {other:?}; expected add, update or remove"
            ));
        }
    }
    Ok(())
}

/// `GET /api/channels/{ch}/drafts/{draft}/yaml?pool=`: the pool's profile
/// with the draft's edits, as it would read in `channel.yaml`.
pub(super) fn draft_yaml(
    state: &mut AppState,
    key: &str,
    id: &str,
    query: &str,
) -> Result<String, (u16, String)> {
    let params = parse_query(query);
    let pool_name = params
        .get("pool")
        .ok_or_else(|| (400, "missing `pool`".to_string()))?;
    let loc = require(state, key).map_err(|e| (400, e))??;
    let pool = pools_of(&loc.channel)
        .into_iter()
        .find(|p| p.name == *pool_name)
        .ok_or_else(|| {
            (
                404,
                format!("no pool named {pool_name:?} in channel {key:?}"),
            )
        })?;
    let draft = state.pools.drafts.touch(key, id).map_err(|e| (404, e))?;
    Ok(match draft.profiles.get(pool_name) {
        Some(edited) => profile_yaml(edited),
        None => profile_yaml(&pool.profile),
    })
}

/// `DELETE /api/channels/{ch}/drafts/{draft}`
pub(super) fn api_draft_discard(state: &mut AppState, key: &str, id: &str) -> Answer {
    if let Err(e) = state.pools.drafts.touch(key, id) {
        return not_found(e);
    }
    state.pools.drafts.live.remove(id);
    tracing::info!(
        event = "ui.draft.discard",
        draft = id,
        channel = key,
        "draft discarded"
    );
    Ok((200, json!({ "discarded": id })))
}

/// One picked item, ready for the schedule — title/show/season/episode read
/// from `entry` (the caller's own catalog lookup, reused rather than
/// repeated here — see [`simulate_schedule`]'s grouping loop), plus its own
/// `audit` record (the plugin's `audit()` output `score::pick` already
/// merged into `metadata.audit`, #389/#392/#393) with every near-miss's id
/// resolved to a title too, so the inspector never has to look anything up
/// itself.
fn picked_item_json(
    catalog: &Catalog,
    id: &str,
    metadata: Option<&Value>,
    entry: Option<&CatalogEntry>,
) -> Value {
    let (title, year, show, season, episode) = match entry {
        Some(e) => (e.title.clone(), e.year, e.show.clone(), e.season, e.episode),
        None => ("<unknown>".to_string(), None, None, None, None),
    };
    json!({
        "id": id,
        "title": title,
        "year": year,
        "show": show,
        "season": season,
        "episode": episode,
        "metadata": metadata,
        "audit": enrich_audit(catalog, metadata),
    })
}

/// The first `audit()` record `score::pick` attached to this item's
/// `metadata.audit` (module docs: `pick()` runs `audit()` itself and merges
/// its stage records in, keyed to the picked item), with every
/// `detail.near_misses[].id` given the `label` the Schedule and Guide show
/// (`channel::near_miss_titles`) — the near-miss list is entry ids and a
/// score/reason on its own (see `taste-cosine.rhai`'s `audit()`), useless to a
/// reader without knowing what they name.
fn enrich_audit(catalog: &Catalog, metadata: Option<&Value>) -> Option<Value> {
    let stages = metadata?.get("audit")?;
    let mut audit = stages
        .as_array()?
        .iter()
        .find(|stage| stage.get("stage").and_then(Value::as_str) != Some("select"))?
        .clone();
    let labels = super::channel::near_miss_titles(catalog, std::slice::from_ref(stages), |_| true)
        .unwrap_or_else(|e| {
            tracing::warn!(event = "ui.pools.near_miss_titles", error = %e, "near-miss labels unavailable");
            HashMap::new()
        });
    let near_misses = audit
        .get_mut("detail")
        .and_then(|d| d.get_mut("near_misses"))
        .and_then(|nm| nm.as_array_mut());
    if let Some(near_misses) = near_misses {
        for row in near_misses.iter_mut() {
            let label = row
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| labels.get(id));
            if let (Some(label), Some(obj)) = (label.cloned(), row.as_object_mut()) {
                obj.insert("label".to_string(), json!(label));
            }
        }
    }
    Some(audit)
}

/// The `pool.profile` index an entry of `ctx.profile` edits: its 1-based
/// `position` within the inline list, less one. `ctx.profile` omits
/// `exclude`/`require` entries and lists `profile_files` entries first, so its
/// own order is not `pool.profile`'s. A file entry has no `pool.profile` slot
/// (the lab edits the working copy's inline list only), so its index is null.
fn inline_index(entry: &serde_json::Map<String, Value>) -> Value {
    let inline = entry.get("origin").and_then(Value::as_str) == Some("inline");
    match entry.get("position").and_then(Value::as_u64) {
        Some(pos) if inline && pos >= 1 => json!(pos - 1),
        _ => Value::Null,
    }
}

fn profile_json(cache: &ScoreCache, pool_name: &str) -> Value {
    let Some(resolved) = cache.profile(pool_name) else {
        return json!({ "entries": [], "ignore_keywords": [], "exclusions": [] });
    };
    let entries: Vec<Value> = resolved
        .entries
        .iter()
        .map(|dyn_entry| {
            let mut v = rhai::serde::from_dynamic::<Value>(dyn_entry).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                let index = inline_index(obj);
                obj.insert("index".to_string(), index);
            }
            v
        })
        .collect();
    let ignore_keywords: Vec<Value> = resolved
        .ignore_keywords
        .iter()
        .map(|d| rhai::serde::from_dynamic::<Value>(d).unwrap_or(Value::Null))
        .collect();
    let exclusions: Vec<Value> = resolved
        .exclusions
        .iter()
        .map(|x| {
            json!({
                "reference": x.reference,
                "origin": x.origin,
                "entry_ids": x.entry_ids,
            })
        })
        .collect();
    json!({
        "entries": entries,
        "ignore_keywords": ignore_keywords,
        "exclusions": exclusions,
    })
}

/// How long the dashboard keeps the explorer's keyword list before walking
/// `GET /keywords` again (25 pages, 1.7 MB, 4.5 s on prod).
const KEYWORDS_FRESH: std::time::Duration = std::time::Duration::from_secs(600);

/// Every stored keyword and its spellings, from the cache when it is fresh.
fn keyword_list(state: &AppState) -> Result<super::KeywordList, String> {
    let explorer = state.plexdb.as_ref().ok_or_else(|| {
        format!(
            "{} is not set, so there are no keywords to search",
            crate::plexdb_ex::URL_ENV
        )
    })?;
    let mut slot = state.keywords.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, list)) = slot.as_ref()
        && at.elapsed() < KEYWORDS_FRESH
    {
        return Ok(Arc::clone(list));
    }
    let list = Arc::new(
        explorer
            .keywords()
            .map_err(|e| format!("cannot read the plex-db-ex explorer: {e}"))?,
    );
    *slot = Some((std::time::Instant::now(), Arc::clone(&list)));
    Ok(list)
}

/// `GET /api/search/keyword?q=`: up to 30 `(surface, keyword)` pairs whose
/// spelling or stored form contains `q`, case-insensitively, by surface.
pub(super) fn api_search_keyword(state: &AppState, query: &str) -> Result<(u16, Value), String> {
    let params = parse_query(query);
    let q = params.get("q").cloned().unwrap_or_default().to_lowercase();
    let list = keyword_list(state)?;
    let mut rows: Vec<(&str, &str)> = list
        .iter()
        .flat_map(|(keyword, surfaces)| {
            surfaces.iter().map(move |s| (s.as_str(), keyword.as_str()))
        })
        .filter(|(surface, keyword)| surface.to_lowercase().contains(&q) || keyword.contains(&q))
        .collect();
    rows.sort();
    rows.dedup();
    rows.truncate(30);
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|(surface, keyword)| json!({ "surface": surface, "keyword": keyword }))
        .collect();
    Ok((200, json!({ "results": rows })))
}

pub(super) fn api_search_tag(state: &AppState, query: &str) -> Result<(u16, Value), String> {
    let params = parse_query(query);
    let namespace = params
        .get("namespace")
        .ok_or_else(|| "missing `namespace`".to_string())?;
    let ns: TagNs = namespace
        .parse()
        .map_err(|e: String| format!("bad namespace {namespace:?}: {e}"))?;
    let q = params.get("q").cloned().unwrap_or_default();
    let values = state
        .catalog
        .search_tag_values(ns, &q, 30)
        .map_err(|e| e.to_string())?;
    Ok((200, json!({ "results": values })))
}

pub(super) fn api_search_item(state: &AppState, query: &str) -> Result<(u16, Value), String> {
    let params = parse_query(query);
    let q = params.get("q").cloned().unwrap_or_default();
    let rows = state
        .catalog
        .search_titles(&q, 30)
        .map_err(|e| e.to_string())?;
    let ids: Vec<String> = rows.iter().map(|(id, _, _)| id.clone()).collect();
    let mut facts = snapshot_facts(state, &ids).unwrap_or_else(|e| {
        tracing::warn!(
            event = "audio.search_hint_unavailable",
            error = %e,
            "item search carries no audio hints"
        );
        Default::default()
    });

    let results: Vec<Value> = rows
        .into_iter()
        .map(|(id, title, year)| {
            let audio = facts.remove(&id).unwrap_or(Value::Null);
            json!({ "id": id, "title": title, "year": year, "audio": audio })
        })
        .collect();
    Ok((200, json!({ "results": results })))
}

/// The audio facts the explorer holds for `ids`, or why it cannot say.
fn snapshot_facts(
    state: &AppState,
    ids: &[String],
) -> Result<std::collections::HashMap<String, Value>, String> {
    crate::audio_facts::facts_for_entries(state.plexdb.as_ref(), ids)
}

/// `GET /api/audio/{entry_id}`: the entry's audio facts from the explorer, the
/// same JSON `just facts <entry>` prints. 404 when the entry is unknown; 503
/// with an `error` string when the explorer is unset or unreachable, so a
/// broken explorer never reads as "not analyzed".
pub(super) fn api_audio_fact(state: &AppState, entry_id: &str) -> Result<(u16, Value), String> {
    if state
        .catalog
        .entry(entry_id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Ok((
            404,
            json!({"error": format!("no catalog entry {entry_id:?}")}),
        ));
    }
    Ok(match snapshot_facts(state, &[entry_id.to_string()]) {
        Ok(mut facts) => {
            let facts = facts.remove(entry_id).unwrap_or(Value::Null);
            (
                200,
                json!({"entry_id": entry_id, "analyzed": !facts.is_null(), "facts": facts}),
            )
        }
        Err(error) => (503, json!({"entry_id": entry_id, "error": error})),
    })
}

/// How long a coverage count stands before the next request starts another:
/// 6 h for a full count, a minute for one that could not read the explorer.
fn coverage_fresh_for(counted: &Value) -> std::time::Duration {
    if counted["problem"].is_null() {
        std::time::Duration::from_secs(6 * 3600)
    } else {
        std::time::Duration::from_secs(60)
    }
}

/// The last coverage count and whether one is running.
#[derive(Debug, Default)]
pub(super) struct Coverage {
    counted: Option<(std::time::Instant, Value)>,
    running: bool,
}

/// `GET /api/health/audio`: how many catalog entries the plex-db-ex store
/// holds audio facts for, and which explorer answered. Counting walks every
/// title in the store (66 s on prod), so it runs on its own thread: the reply
/// is the last count, with `counting: true` while a new one runs, and the
/// first request after start answers zeros and `counting: true`.
pub(super) fn api_health_audio(state: &AppState) -> Result<(u16, Value), String> {
    let mut slot = state.coverage.lock().unwrap_or_else(|e| e.into_inner());
    let stale = slot
        .counted
        .as_ref()
        .is_none_or(|(at, v)| at.elapsed() >= coverage_fresh_for(v));
    if stale && !slot.running {
        let live = state.catalog.live_entry_ids().map_err(|e| e.to_string())?;
        slot.running = true;
        let explorer = state.plexdb.clone();
        let shared = Arc::clone(&state.coverage);
        std::thread::spawn(move || {
            let counted = crate::audio_facts::coverage(live, explorer.as_ref());
            let mut slot = shared.lock().unwrap_or_else(|e| e.into_inner());
            slot.counted = Some((std::time::Instant::now(), counted));
            slot.running = false;
        });
    }
    let mut body = match &slot.counted {
        Some((_, v)) => v.clone(),
        None => json!({
            "entries": 0, "in_store": 0, "with_facts": 0, "without_facts": 0,
            "explorer": { "url": state.plexdb.as_ref().map(|e| e.base()), "env": crate::plexdb_ex::URL_ENV },
            "problem": null,
        }),
    };
    body["counting"] = json!(slot.running);
    Ok((200, body))
}

#[cfg(test)]
mod tests {
    use super::super::{Reply, dispatch};
    use super::*;
    use crate::catalog::{EntrySource, Source};

    #[test]
    fn a_coverage_count_that_could_not_read_the_explorer_is_retried_within_a_minute() {
        let ok = json!({"with_facts": 10, "problem": null});
        let failed =
            json!({"with_facts": 0, "problem": "cannot read the plex-db-ex explorer: refused"});
        assert_eq!(
            coverage_fresh_for(&ok),
            std::time::Duration::from_secs(6 * 3600)
        );
        assert_eq!(
            coverage_fresh_for(&failed),
            std::time::Duration::from_secs(60)
        );
    }

    #[test]
    fn inline_index_follows_position_not_ctx_profile_order() {
        let entry = |v: Value| v.as_object().unwrap().clone();
        // Inline entry 3 in the file, though `exclude:` entries 1-2 and a
        // file entry came before it in the list: slot 2 of `pool.profile`.
        assert_eq!(
            inline_index(&entry(json!({"origin": "inline", "position": 3}))),
            json!(2)
        );
        assert_eq!(
            inline_index(&entry(json!({"origin": "profile.yaml", "position": 1}))),
            Value::Null
        );
    }

    /// A station of two channels over a four-movie catalog and a fake
    /// plex-db-ex explorer: `foryou` ranks movies with the committed taste-cosine script,
    /// `plain` has one CEL pool. Account 42 watched `mov-a` (keywords contact
    /// and time), so `mov-c` (contact) and `mov-d` (time, desert) rank on
    /// profile alone; a `desert` entry lifts `mov-d`.
    struct Fixture {
        _dir: tempfile::TempDir,
        _explorer: crate::plexdb_ex::fake::Server,
        state: AppState,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut store = crate::plexdb_ex::fake::Store::default();
        for (id, keyword) in [
            ("mov-a", "contact"),
            ("mov-a", "time"),
            ("mov-c", "contact"),
            ("mov-d", "time"),
            ("mov-d", "desert"),
        ] {
            store.fact(id, "keywords", "keyword", keyword);
        }
        store.item("mov-b", "movie");
        store.keyword("desert", &["desert"]);
        store.keyword("contact", &["contact"]);
        // mov-a's one play, split evenly over its two keywords (ADR-0011's
        // sqrt(seasons) weight is 1 for a film); the only account, so the
        // house vector is the same.
        let taste = json!({"attributes": [
            {"namespace": "keywords", "key": "keyword", "value": "contact", "weight": 0.5},
            {"namespace": "keywords", "key": "keyword", "value": "time", "weight": 0.5}
        ], "shows_without_seasons": []});
        store.pooled_taste = Some(taste.clone());
        let account = store.account(42);
        account.watched = vec!["mov-a".into()];
        account.taste = taste;
        let explorer = crate::plexdb_ex::fake::serve(store);

        let plugin = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/plugins/taste-cosine.rhai")
            .canonicalize()
            .unwrap();
        let channels = root.join("channels");
        for name in ["foryou", "plain"] {
            std::fs::create_dir_all(channels.join(name)).unwrap();
        }
        std::fs::write(
            channels.join("foryou/channel.yaml"),
            format!(
                "number: 2\nname: foryou\ndisplay_name: \"For You\"\nwindow_days: 1\n\
                 roll_interval: \"60s\"\nretention_days: 1\n\
                 scoring:\n  nominal_item_secs: 5400\n\
                 rule:\n  blocks:\n    - mode: all\n      program:\n        title: \"For You\"\n      pools:\n\
                 \x20       - name: movies\n          plugin: \"{plugin}\"\n\
                 \x20         capabilities: [catalog_read, http]\n\
                 \x20         config:\n            exploration_fraction: 0.0\n\
                 \x20           plexdb_url: \"{explorer}\"\n\
                 \x20         select: round_robin\n          advance: restart\n\
                 \x20     pattern:\n        - pool: movies\n          take: 2\n",
                plugin = plugin.display(),
                explorer = explorer.url
            ),
        )
        .unwrap();
        std::fs::write(
            channels.join("plain/channel.yaml"),
            "number: 3\nname: plain\nwindow_days: 1\nroll_interval: \"60s\"\nretention_days: 1\n\
             scoring:\n  nominal_item_secs: 5400\n\
             rule:\n  blocks:\n    - mode: all\n      program:\n        title: \"Plain\"\n      pools:\n\
             \x20       - name: films\n          expr: 'item.type == \"movie\"'\n\
             \x20     pattern:\n        - pool: films\n          take: 1\n",
        )
        .unwrap();
        let station = root.join("station.yaml");
        std::fs::write(
            &station,
            "tz: \"America/Chicago\"\noutput_base: out\nchannels:\n  - channels/*/channel.yaml\n\
             catalog_path: catalog.db\ncatalog_refresh_secs: 86400\n\
             normalization:\n  audio:\n    format: aac\n    bitrate_kbps: 192\n    buffer_kbps: 384\n    channels: 2\n    sample_rate_hz: 48000\n    normalize_loudness: false\n  video:\n    format: h264\n    bit_depth: 8\n    width: 1280\n    height: 720\n    bitrate_kbps: 2000\n    buffer_kbps: 4000\n  subtitle:\n    mode: convert\n",
        )
        .unwrap();

        let catalog_path = root.join("catalog.db");
        let catalog = Catalog::open(&catalog_path).unwrap();
        for id in ["mov-a", "mov-b", "mov-c", "mov-d"] {
            catalog
                .upsert_entry(&CatalogEntry::new(id, "movie", id, Source::Plex))
                .unwrap();
            catalog
                .add_source(&EntrySource {
                    source: Source::LocalFs,
                    source_id: format!("fs-{id}"),
                    entry_id: id.to_string(),
                    playback_path: format!("/media/{id}.mkv"),
                    last_seen: None,
                    missing_since: None,
                    unairable_reason: None,
                })
                .unwrap();
        }
        drop(catalog);
        let state = AppState {
            catalog: Catalog::open_readonly(&catalog_path).unwrap(),
            pools: PoolState::default(),
            review: ReviewState::new(
                station.clone(),
                catalog_path.clone(),
                Some(crate::plexdb_ex::Explorer::new(&explorer.url)),
            ),
            mcp: None,
            arr: super::arr::ArrEnv::default(),
            plexdb: Some(crate::plexdb_ex::Explorer::new(&explorer.url)),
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
        Fixture {
            _dir: dir,
            _explorer: explorer,
            state,
        }
    }

    fn call(state: &mut AppState, method: Method, path: &str, body: &str) -> (u16, Value) {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        match dispatch(state, &method, path, query, body) {
            Reply::Json(status, body) => (status, body),
            _ => panic!("{path} did not answer JSON"),
        }
    }

    fn open_draft(state: &mut AppState, channel: &str) -> String {
        let (status, body) = call(
            state,
            Method::Post,
            &format!("/api/channels/{channel}/drafts"),
            "{\"account\": 42}",
        );
        assert_eq!(status, 200, "{body}");
        body["draft"].as_str().unwrap().to_string()
    }

    /// A draft that names no account, so it scores for the channel's own.
    fn open_channel_account_draft(state: &mut AppState, channel: &str) -> String {
        let (status, body) = call(
            state,
            Method::Post,
            &format!("/api/channels/{channel}/drafts"),
            "",
        );
        assert_eq!(status, 200, "{body}");
        body["draft"].as_str().unwrap().to_string()
    }

    fn add_desert(state: &mut AppState, draft: &str) -> (u16, Value) {
        call(
            state,
            Method::Post,
            &format!("/api/channels/foryou/drafts/{draft}/edits"),
            r#"{"op":"add","pool":"movies","entry":{"keyword":"desert","weight":9.0}}"#,
        )
    }

    fn order(body: &Value) -> Vec<String> {
        body["pools"]["movies"]["ranking"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Find a title answers for every pool of every channel from the pool's sources, and ranks only on request.
    #[test]
    fn find_says_which_pools_could_draw_a_title() {
        let mut f = fixture();
        let (_, scored) = call(&mut f.state, Method::Get, "/api/channels/foryou/pools?pool=movies", "");
        let id = order(&scored)[0].clone();
        let (status, head) = call(&mut f.state, Method::Get, &format!("/api/find?id={id}"), "");
        assert_eq!(status, 200, "{head}");
        assert!(head["channels"].as_array().unwrap().contains(&json!("foryou")), "{head}");
        let mut found = json!({ "channels": [] });
        for ch in ["foryou", "plain"] {
            let (status, one) = call(&mut f.state, Method::Get, &format!("/api/find/channel?channel={ch}&id={id}"), "");
            assert_eq!(status, 200, "{one}");
            found["channels"].as_array_mut().unwrap().push(one);
        }
        let pool = |channel: &str, name: &str| {
            let c = found["channels"].as_array().unwrap().iter().find(|c| c["channel"] == channel).unwrap();
            c["pools"].as_array().unwrap().iter().find(|p| p["pool"] == name).unwrap().clone()
        };
        let movies = pool("foryou", "movies");
        assert_eq!(movies["verdict"], "in_pool", "{movies}");
        assert_eq!(movies["scored"], true, "{movies}");
        assert_eq!(movies["anytime"], true, "{movies}");
        assert_eq!(pool("plain", "films")["scored"], false);
        let (status, checked) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/find/check?channel=foryou&pool=movies&id={id}"),
            "",
        );
        assert_eq!((status, &checked["verdict"], &checked["pool"]), (200, &json!("in_pool"), &json!("movies")), "{checked}");
        let (status, rank) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/find/rank?channel=foryou&pool=movies&id={id}"),
            "",
        );
        assert_eq!(status, 200, "{rank}");
        assert_eq!(rank["rank"], 1, "{rank}");
        let (status, none) = call(&mut f.state, Method::Get, "/api/find?id=nope", "");
        assert_eq!(status, 404, "{none}");
    }

    #[test]
    fn pools_lists_a_scored_and_a_plain_channel() {
        let mut f = fixture();
        let (status, bare) = call(&mut f.state, Method::Get, "/api/channels/foryou/pools", "");
        assert_eq!(status, 200, "{bare}");
        assert_eq!(bare["pools"]["movies"]["ranked"], false, "{bare}");
        assert_eq!(bare["pools"]["movies"]["ranking"], json!([]), "{bare}");
        assert_eq!(bare["schedules"]["list"], json!([]), "{bare}");
        assert_eq!(bare["schedules"]["anytime"], json!(["movies"]), "{bare}");
        let (status, scored) = call(
            &mut f.state,
            Method::Get,
            "/api/channels/foryou/pools?pool=movies",
            "",
        );
        assert_eq!(status, 200, "{scored}");
        assert_eq!(scored["pools"]["movies"]["ranked"], true, "{scored}");
        assert_eq!(scored["order"], json!(["movies"]));
        assert_eq!(scored["pools"]["movies"]["scored"], true);
        assert_eq!(scored["pools"]["movies"]["error"], Value::Null);
        assert!(!order(&scored).is_empty(), "{scored}");

        let (status, plain) = call(
            &mut f.state,
            Method::Get,
            "/api/channels/plain/pools?pool=films",
            "",
        );
        assert_eq!(status, 200, "{plain}");
        assert_eq!(plain["pools"]["films"]["scored"], false, "{plain}");
        assert_eq!(
            plain["pools"]["films"]["sources"],
            json!({"expr": "item.type == \"movie\""})
        );
        let films = &plain["pools"]["films"];
        assert_eq!(films["member_count"], 4, "{films}");
        let groups = films["member_groups"].as_array().unwrap();
        let ids: Vec<&str> = groups
            .iter()
            .map(|g| {
                assert_eq!(g["show"], Value::Null, "a film is a group of its own: {g}");
                g["items"][0]["id"].as_str().unwrap()
            })
            .collect();
        assert_eq!(ids, ["mov-a", "mov-b", "mov-c", "mov-d"]);
        assert_eq!(groups[0]["items"][0]["kind"], "movie");
        assert_eq!(films["order_random"], false);
    }

    #[test]
    fn members_group_under_their_show_where_it_first_appears() {
        let entry = |id: &str, show: Option<&str>, ms: i64| {
            let mut e = CatalogEntry::new(
                id,
                if show.is_some() { "episode" } else { "movie" },
                id,
                Source::Plex,
            );
            e.show = show.map(str::to_string);
            e.duration_ms = Some(ms);
            e
        };
        let rows = [
            entry("f1", Some("Frasier"), 10),
            entry("n1", Some("New Girl"), 20),
            entry("film", None, 30),
            entry("f2", Some("Frasier"), 40),
            entry("n2", Some("New Girl"), 50),
        ];
        let groups = group_members(rows.iter().map(|e| (e.entry_id.as_str(), Some(e))));
        let shape: Vec<(Value, Vec<&str>, i64)> = groups
            .iter()
            .map(|g| {
                let ids = g["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i["id"].as_str().unwrap())
                    .collect();
                (g["show"].clone(), ids, g["runtime_ms"].as_i64().unwrap())
            })
            .collect();
        assert_eq!(
            shape,
            [
                (json!("Frasier"), vec!["f1", "f2"], 50),
                (json!("New Girl"), vec!["n1", "n2"], 70),
                (Value::Null, vec!["film"], 30),
            ]
        );
        assert_eq!(groups[0]["count"], 2);
        assert_eq!(group_members(std::iter::empty()), Vec::<Value>::new());
    }

    #[test]
    fn ranking_near_misses_carry_the_airing_label() {
        let mut f = fixture();
        let (_, scored) = call(
            &mut f.state,
            Method::Get,
            "/api/channels/foryou/pools?pool=movies",
            "",
        );
        let rows: Vec<&Value> = scored["pools"]["movies"]["ranking"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["audit"]["detail"]["near_misses"].as_array())
            .flatten()
            .collect();
        assert!(!rows.is_empty(), "no near-misses in {scored}");
        for row in rows {
            let label = row["label"].as_str().unwrap_or_default();
            assert!(label.starts_with("mov-"), "{row}");
            assert!(row.get("title").is_none(), "{row}");
        }
    }

    #[test]
    fn an_add_edit_changes_the_pools_ranking() {
        let mut f = fixture();
        let draft = open_draft(&mut f.state, "foryou");
        let (_, before) = call(
            &mut f.state,
            Method::Get,
            "/api/channels/foryou/pools?pool=movies",
            "",
        );
        let (status, after) = add_desert(&mut f.state, &draft);
        assert_eq!(status, 200, "{after}");
        assert_eq!(after["draft"]["edits"], 1);
        assert_eq!(after["pools"]["movies"]["edited"], true);
        let (deployed, edited) = (order(&before), order(&after));
        assert_ne!(deployed, edited, "the edit left the ranking alone: {after}");
        let moved = after["pools"]["movies"]["ranking"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == "mov-d")
            .unwrap();
        let place = |order: &[String]| order.iter().position(|id| id == "mov-d").unwrap() as i64;
        assert_eq!(
            moved["movement"].as_i64().unwrap(),
            place(&deployed) - place(&edited)
        );
        assert!(moved["movement"].as_i64().unwrap() > 0, "{moved}");
    }

    #[test]
    fn two_drafts_on_one_channel_do_not_see_each_others_edits() {
        let mut f = fixture();
        let (a, b) = (
            open_draft(&mut f.state, "foryou"),
            open_draft(&mut f.state, "foryou"),
        );
        assert_ne!(a, b);
        let (_, edited) = add_desert(&mut f.state, &a);
        let (status, other) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/channels/foryou/pools?draft={b}&pool=movies"),
            "",
        );
        assert_eq!(status, 200, "{other}");
        assert_eq!(other["draft"]["edits"], 0);
        assert_eq!(other["pools"]["movies"]["edited"], false);
        let (_, deployed) = call(
            &mut f.state,
            Method::Get,
            "/api/channels/foryou/pools?pool=movies",
            "",
        );
        assert_eq!(order(&other), order(&deployed));
        assert_ne!(order(&other), order(&edited));
    }

    #[test]
    fn the_yaml_is_the_edited_profile_and_a_discarded_draft_is_gone() {
        let mut f = fixture();
        let draft = open_draft(&mut f.state, "foryou");
        add_desert(&mut f.state, &draft);
        let yaml = draft_yaml(&mut f.state, "foryou", &draft, "pool=movies").unwrap();
        assert!(yaml.starts_with("profile:\n"), "{yaml}");
        assert!(
            yaml.contains("keyword: desert") && yaml.contains("weight: 9"),
            "{yaml}"
        );

        let (status, _) = call(
            &mut f.state,
            Method::Delete,
            &format!("/api/channels/foryou/drafts/{draft}"),
            "",
        );
        assert_eq!(status, 200);
        let (status, body) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/channels/foryou/pools?draft={draft}"),
            "",
        );
        assert_eq!(status, 404, "{body}");
        assert_eq!(
            draft_yaml(&mut f.state, "foryou", &draft, "pool=movies")
                .unwrap_err()
                .0,
            404
        );
    }

    #[test]
    fn a_draft_belongs_to_its_channel_and_the_server_keeps_a_bounded_number() {
        let mut f = fixture();
        let draft = open_draft(&mut f.state, "foryou");
        let (status, _) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/channels/plain/pools?draft={draft}"),
            "",
        );
        assert_eq!(status, 404);
        for _ in 0..MAX_DRAFTS + 3 {
            open_draft(&mut f.state, "foryou");
        }
        assert_eq!(f.state.pools.draft_count(), MAX_DRAFTS);
    }

    #[test]
    fn a_bad_edit_is_refused_and_leaves_the_draft_unchanged() {
        let mut f = fixture();
        let draft = open_draft(&mut f.state, "foryou");
        for body in [
            r#"{"op":"add","pool":"movies","entry":{"keyword":"x","genre":"y","weight":1}}"#,
            r#"{"op":"update","pool":"movies","entry":{"index":7,"weight":1}}"#,
            r#"{"op":"add","pool":"nope","entry":{"keyword":"x","weight":1}}"#,
        ] {
            let (status, resp) = call(
                &mut f.state,
                Method::Post,
                &format!("/api/channels/foryou/drafts/{draft}/edits"),
                body,
            );
            assert_eq!(status, 400, "{body}: {resp}");
        }
        let (_, pools) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/channels/foryou/pools?draft={draft}"),
            "",
        );
        assert_eq!(pools["draft"]["edits"], 0);
    }

    /// Asks again until both simulations have finished.
    fn settled(state: &mut AppState, query: &str) -> Value {
        for _ in 0..1200 {
            let (status, body) = call(state, Method::Get, query, "");
            if status == 200 {
                return body;
            }
            assert_eq!(status, 202, "{body}");
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the simulations never finished");
    }

    #[test]
    fn deployed_and_draft_simulations_are_cached_under_different_keys() {
        let mut f = fixture();
        let draft = open_draft(&mut f.state, "foryou");
        add_desert(&mut f.state, &draft);
        let query = format!("/api/channels/foryou/review?draft={draft}&project=1d");
        let body = settled(&mut f.state, &query);
        let (dep, dra) = (
            body["deployed"]["projection"]["key"]
                .as_str()
                .unwrap()
                .to_string(),
            body["draft"]["projection"]["key"]
                .as_str()
                .unwrap()
                .to_string(),
        );
        assert_ne!(dep, dra);
        assert_eq!(
            body["draft"]["projection"]["inputs"]["draft"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        assert_ne!(
            body["deployed"]["projection"]["inputs"]["draft"],
            body["draft"]["projection"]["inputs"]["draft"]
        );
        assert_eq!(
            body["draft"]["projection"]["changed"],
            json!([]),
            "the first draft projection has no earlier draft to differ from"
        );

        // A second draft with the identical edit set is the same projection:
        // it answers at once, with no 202.
        let again = open_draft(&mut f.state, "foryou");
        add_desert(&mut f.state, &again);
        let (status, hit) = call(
            &mut f.state,
            Method::Get,
            &format!("/api/channels/foryou/review?draft={again}&project=1d"),
            "",
        );
        assert_eq!(status, 200, "{hit}");
        assert_eq!(hit["draft"]["projection"]["key"], dra.as_str());
        assert_eq!(hit["deployed"]["projection"]["key"], dep.as_str());
    }

    #[test]
    fn a_draft_that_changes_what_airs_names_the_airings_that_moved() {
        let mut f = fixture();
        let draft = open_draft(&mut f.state, "foryou");
        add_desert(&mut f.state, &draft);
        let body = settled(
            &mut f.state,
            &format!("/api/channels/foryou/review?draft={draft}&project=3d"),
        );
        let changed = body["diff"]["changed_airings"].as_array().unwrap();
        assert!(!changed.is_empty(), "{}", body["diff"]);
        let first = &changed[0];
        assert!(
            first["id"].is_string() && first["start"].is_i64(),
            "{first}"
        );
        assert_ne!(first["id"], first["was"], "{first}");
        assert_eq!(
            body["deployed"]["span"]["label"], "real + 3 days projected",
            "the draft window is the deployed window"
        );

        // A draft with no edit and the channel's own account is the deployed
        // schedule: nothing changed.
        let idle = open_channel_account_draft(&mut f.state, "foryou");
        let same = settled(
            &mut f.state,
            &format!("/api/channels/foryou/review?draft={idle}&project=3d"),
        );
        assert_eq!(same["diff"]["changed_airings"], json!([]));
    }

    #[test]
    fn an_account_only_draft_is_scored_for_that_account() {
        let mut f = fixture();
        let own = open_channel_account_draft(&mut f.state, "foryou");
        let other = open_draft(&mut f.state, "foryou");
        let own_body = settled(
            &mut f.state,
            &format!("/api/channels/foryou/review?draft={own}&project=1d"),
        );
        let other_body = settled(
            &mut f.state,
            &format!("/api/channels/foryou/review?draft={other}&project=1d"),
        );
        assert_eq!(
            own_body["draft"]["projection"]["key"], own_body["deployed"]["projection"]["key"],
            "the channel's own account with no edit is the deployed projection"
        );
        assert_ne!(
            other_body["draft"]["projection"]["key"], other_body["deployed"]["projection"]["key"],
            "a different account is its own projection"
        );
        assert_ne!(
            other_body["draft"]["projection"]["inputs"]["draft"],
            other_body["deployed"]["projection"]["inputs"]["draft"]
        );
    }

    #[test]
    fn a_missing_draft_is_a_404_on_the_review() {
        let mut f = fixture();
        let (status, body) = call(
            &mut f.state,
            Method::Get,
            "/api/channels/foryou/review?draft=nope",
            "",
        );
        assert_eq!(status, 404, "{body}");
    }
}
