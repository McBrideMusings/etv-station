//! Find a title: for one catalog entry, every pool on every channel and whether the entry could be
//! drawn from it, with the reason when it cannot. `GET /api/find?id=<entry id>` answers from the
//! pool's sources and its profile's `exclude`/`require` entries only, which are catalog queries and
//! take milliseconds once a pool's profile is resolved. Resolving one (a lookup of thousands of ids per
//! keyword) takes seconds, so a pool whose profile is not yet resolved answers `checking` and
//! `GET /api/find/check?channel=&pool=&id=` resolves it (cached until the channel file changes); ranking a
//! pool takes seconds more, so the rank is `GET /api/find/rank?channel=&pool=&id=`, which reuses the
//! Pools page's cached ranking.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};

use super::pools::{
    Located, Lookup, baseline, build_scorer, default_account, locate, mtime, pools_of,
    schedules_json,
};
use super::{AppState, lineup, parse_query};
use crate::config;
use crate::score::ScoreCache;

type Answer = Result<(u16, Value), String>;

/// Where a pool airs, from `schedules_json`: each schedule hour range whose slot draws from it, and
/// whether the any-time blocks do.
fn airs(schedules: &Value, pool: &str) -> (Vec<Value>, bool) {
    let has = |v: &Value| {
        v["pools"]
            .as_array()
            .is_some_and(|a| a.iter().any(|p| p == pool))
    };
    let mut out = Vec::new();
    for s in schedules["list"].as_array().into_iter().flatten() {
        for h in s["hours"].as_array().into_iter().flatten() {
            if has(h) {
                out.push(json!({
                    "schedule": s["name"],
                    "dates": s["dates"],
                    "weekdays": s["weekdays"],
                    "range": h["range"],
                    "slot": h["slot"],
                }));
            }
        }
    }
    let anytime = schedules["anytime"]
        .as_array()
        .is_some_and(|a| a.iter().any(|p| p == pool));
    (out, anytime)
}

/// A pool's resolved profile, from the cache when the channel file is unchanged since it was resolved.
/// With `resolve` false, `None` when it is not cached yet.
fn resolved_profile(
    state: &mut AppState,
    key: &str,
    loc: &Located,
    pool: &config::Pool,
    resolve: bool,
) -> Result<Option<Arc<crate::profile::ResolvedProfile>>, String> {
    let stamp = mtime(&loc.config_path);
    let cache_key = (key.to_string(), pool.name.clone());
    if let Some((at, p)) = state.pools.resolved.get(&cache_key)
        && *at == stamp
    {
        return Ok(Some(Arc::clone(p)));
    }
    if pool.profile.is_empty() && pool.profile_files.is_empty() && pool.ignore_keywords.is_empty() {
        return Ok(Some(Arc::default()));
    }
    if !resolve {
        return Ok(None);
    }
    let mut cache = ScoreCache::default();
    cache.explorer = state.plexdb.clone();
    cache.prepare_profile(&state.catalog, pool, &loc.dir)?;
    let profile = Arc::new(cache.profile(&pool.name).cloned().unwrap_or_default());
    state
        .pools
        .resolved
        .insert(cache_key, (stamp, Arc::clone(&profile)));
    Ok(Some(profile))
}

/// One pool's answer for `id`: `in_pool`, `not_in_sources`, `excluded`, `not_required`, `unchecked`, or
/// (with `resolve` false) `checking` when the pool's profile has to be resolved before it can say.
fn pool_verdict(
    state: &mut AppState,
    key: &str,
    loc: &Located,
    pool: &config::Pool,
    id: &str,
    resolve: bool,
) -> Value {
    if pool.plugin.is_none() {
        return match crate::pattern::unscored_pool_ids(&state.catalog, pool, &loc.channel.groups) {
            Ok(ids) if ids.iter().any(|i| i == id) => {
                json!({ "verdict": "in_pool", "scored": false })
            }
            Ok(_) => json!({
                "verdict": "not_in_sources",
                "sources": pool.expr.as_ref().map_or(Value::Null, |e| json!({ "expr": e })),
            }),
            Err(e) => json!({ "verdict": "unchecked", "reason": e }),
        };
    }
    let scorer = match build_scorer(state, &loc.dir, pool) {
        Ok(s) => s,
        Err(e) => return json!({ "verdict": "unchecked", "reason": e }),
    };
    let sources = scorer
        .sources_effective
        .clone()
        .map(|pairs| Value::Object(pairs.into_iter().map(|(k, v)| (k, json!(v))).collect()))
        .unwrap_or(Value::Null);
    let ids = match crate::score::resolve_source_ids(
        &state.catalog,
        &scorer.plugin_path,
        scorer.pool.sources.as_ref(),
    ) {
        Ok(ids) => ids,
        Err(e) => return json!({ "verdict": "unchecked", "reason": e }),
    };
    if !ids.iter().any(|i| i == id) {
        return json!({ "verdict": "not_in_sources", "sources": sources });
    }
    let profile = match resolved_profile(state, key, loc, &scorer.pool, resolve) {
        Ok(Some(p)) => p,
        Ok(None) => return json!({ "verdict": "checking", "sources": sources }),
        Err(e) => {
            return json!({ "verdict": "unchecked", "reason": format!("profile: {e}"), "sources": sources });
        }
    };
    if let Some(x) = profile
        .exclusions
        .iter()
        .find(|x| x.entry_ids.iter().any(|i| i == id))
    {
        return json!({ "verdict": "excluded", "reason": x.reference, "sources": sources });
    }
    if !profile.requirements.is_empty()
        && !profile
            .requirements
            .iter()
            .any(|x| x.entry_ids.iter().any(|i| i == id))
    {
        let wanted: Vec<&str> = profile
            .requirements
            .iter()
            .map(|x| x.reference.as_str())
            .collect();
        return json!({ "verdict": "not_required", "reason": wanted.join(" or "), "sources": sources });
    }
    json!({ "verdict": "in_pool", "scored": true, "sources": sources })
}

/// `GET /api/find?id=` → `{id, title, year, channels: [{channel, pools: [{pool, verdict, ...}]}]}`
pub(super) fn api_find(state: &mut AppState, query: &str) -> Answer {
    let params = parse_query(query);
    let id = params.get("id").cloned().unwrap_or_default();
    if id.is_empty() {
        return Err("find needs ?id=<entry id>".to_string());
    }
    let entries = state
        .catalog
        .entries_for(std::slice::from_ref(&id))
        .map_err(|e| e.to_string())?;
    let Some(entry) = entries.get(&id) else {
        return Ok((404, json!({ "error": format!("no catalog entry {id:?}") })));
    };
    let path = &state.options.station;
    let station =
        config::load_for_inspection(path).map_err(|e| format!("load {}: {e}", path.display()))?;
    let base = path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let keys = lineup::lineup_keys(&station.lineup, &base);
    let mut channels = Vec::new();
    for key in keys {
        let loc = match locate(state, &key)? {
            Lookup::Ready(l) => *l,
            Lookup::Missing(_) | Lookup::Broken { .. } => continue,
        };
        let schedules = schedules_json(&loc);
        let mut seen = HashSet::new();
        let pools: Vec<Value> = pools_of(&loc.channel)
            .into_iter()
            .filter(|p| seen.insert(p.name.clone()))
            .map(|pool| {
                let mut v = pool_verdict(state, &key, &loc, pool, &id, false);
                let (on, anytime) = airs(&schedules, &pool.name);
                if let Some(o) = v.as_object_mut() {
                    o.insert("pool".to_string(), json!(pool.name));
                    o.insert("airs".to_string(), json!(on));
                    o.insert("anytime".to_string(), json!(anytime));
                }
                v
            })
            .collect();
        channels.push(json!({ "channel": key, "pools": pools }));
    }
    Ok((
        200,
        json!({ "id": id, "title": entry.title, "year": entry.year, "kind": entry.kind, "channels": channels }),
    ))
}

/// `GET /api/find/rank?channel=&pool=&id=` → `{rank, count}`: the entry's place in the pool's ranking,
/// null when the ranking does not hold it. The first call for a pool ranks it (seconds); later calls and
/// the Pools page read the cached ranking.
pub(super) fn api_find_rank(state: &mut AppState, query: &str) -> Answer {
    let params = parse_query(query);
    let get = |k: &str| params.get(k).cloned().unwrap_or_default();
    let (key, pool_name, id) = (get("channel"), get("pool"), get("id"));
    let loc = match locate(state, &key)? {
        Lookup::Ready(l) => *l,
        Lookup::Missing(m) => return Ok((404, json!({ "error": m }))),
        Lookup::Broken { reason, .. } => {
            return Err(format!("channel {key:?} fails to load: {reason}"));
        }
    };
    let Some(pool) = pools_of(&loc.channel)
        .into_iter()
        .find(|p| p.name == pool_name)
    else {
        return Ok((
            404,
            json!({ "error": format!("no pool {pool_name:?} on {key:?}") }),
        ));
    };
    let scorer = build_scorer(state, &loc.dir, pool)?;
    let account_id = default_account(state, &key, &loc)?;
    let base = baseline(state, &key, &loc, &scorer, account_id)?;
    Ok((
        200,
        json!({ "rank": base.places.get(&id), "count": base.count }),
    ))
}

/// `GET /api/find/check?channel=&pool=&id=` → the pool's verdict for the entry, resolving the pool's profile
/// when it is not cached yet.
pub(super) fn api_find_check(state: &mut AppState, query: &str) -> Answer {
    let params = parse_query(query);
    let get = |k: &str| params.get(k).cloned().unwrap_or_default();
    let (key, pool_name, id) = (get("channel"), get("pool"), get("id"));
    let loc = match locate(state, &key)? {
        Lookup::Ready(l) => *l,
        Lookup::Missing(m) => return Ok((404, json!({ "error": m }))),
        Lookup::Broken { reason, .. } => {
            return Err(format!("channel {key:?} fails to load: {reason}"));
        }
    };
    let Some(pool) = pools_of(&loc.channel)
        .into_iter()
        .find(|p| p.name == pool_name)
    else {
        return Ok((
            404,
            json!({ "error": format!("no pool {pool_name:?} on {key:?}") }),
        ));
    };
    let mut v = pool_verdict(state, &key, &loc, pool, &id, true);
    if let Some(o) = v.as_object_mut() {
        o.insert("pool".to_string(), json!(pool_name));
    }
    Ok((200, v))
}
