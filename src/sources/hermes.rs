use crate::model::{ParsedUsageFile, ParsedUsageRecord, SessionKind, Source, UsageRecord};
use crate::sources::antigravity::split_effort_suffix;
use crate::sources::{ms_to_dt, summarize_records, UsageSource};
use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::debug;

pub struct HermesSource {
  pub root: PathBuf,
}

impl HermesSource {
  pub fn new(root: PathBuf) -> Self {
    Self { root }
  }

  pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("HERMES_HOME")
      .filter(|value| !value.is_empty())
      .map(PathBuf::from)
      .or_else(|| home_dir().map(|home| home.join(".hermes")))
  }

  /// Discover active Hermes `state.db` databases across the default profile and
  /// named profiles (`profiles/<name>/state.db`), deliberately excluding
  /// pre-update backup snapshots and auxiliary databases (`kanban.db`,
  /// `projects.db`, `cron/executions.db`).
  pub fn discover_files(&self) -> Vec<PathBuf> {
    if !self.root.exists() {
      return Vec::new();
    }
    if self.root.is_file() {
      return vec![self.root.clone()];
    }

    let mut files = Vec::new();
    let root_db = self.root.join("state.db");
    if root_db.is_file() {
      files.push(root_db);
    }

    let profiles_dir = self.root.join("profiles");
    if let Ok(entries) = std::fs::read_dir(profiles_dir) {
      let mut profile_dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
      profile_dirs.sort_unstable();
      for profile_dir in profile_dirs {
        let profile_db = profile_dir.join("state.db");
        if profile_db.is_file() {
          files.push(profile_db);
        }
      }
    }

    files
  }

  pub fn parse_file(path: &Path) -> Result<Option<Vec<UsageRecord>>> {
    let records = Self::parse_cache_file(path)?.into_usage_records();
    Ok((!records.is_empty()).then_some(records))
  }

  pub fn parse_cache_file(path: &Path) -> Result<ParsedUsageFile> {
    if !path.exists() {
      return Ok(ParsedUsageFile::new(true, Vec::new()));
    }

    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
      .with_context(|| format!("opening Hermes state database {}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(1000));

    if !table_exists(&conn, "sessions")? {
      return Ok(ParsedUsageFile::new(true, Vec::new()));
    }

    let sessions = load_sessions(&conn)?;
    let user_rounds = load_user_round_counts(&conn);

    let mut complete = true;
    let mut records = Vec::new();
    let mut covered_sessions = HashSet::new();

    if table_exists(&conn, "session_model_usage")? {
      let cols = table_columns(&conn, "session_model_usage")?;
      let sql = format!(
        "SELECT \
           {}, {}, {}, {}, {}, {}, \
           {}, {}, {}, {}, {}, {}, \
           {}, {}, {}, {} \
         FROM session_model_usage \
         ORDER BY session_id, \
                  CASE WHEN {} = '' THEN 0 ELSE 1 END, \
                  COALESCE({}, {}, 0.0), \
                  model",
        col_expr(&cols, "session_id", "''"),
        col_expr(&cols, "model", "''"),
        col_expr(&cols, "billing_provider", "''"),
        col_expr(&cols, "billing_base_url", "''"),
        col_expr(&cols, "billing_mode", "''"),
        col_expr(&cols, "task", "''"),
        col_expr(&cols, "api_call_count", "0"),
        col_expr(&cols, "input_tokens", "0"),
        col_expr(&cols, "output_tokens", "0"),
        col_expr(&cols, "cache_read_tokens", "0"),
        col_expr(&cols, "cache_write_tokens", "0"),
        col_expr(&cols, "reasoning_tokens", "0"),
        col_expr(&cols, "estimated_cost_usd", "NULL"),
        col_expr(&cols, "actual_cost_usd", "NULL"),
        col_expr(&cols, "first_seen", "NULL"),
        col_expr(&cols, "last_seen", "NULL"),
        if cols.contains("task") { "task" } else { "''" },
        if cols.contains("first_seen") {
          "first_seen"
        } else {
          "NULL"
        },
        if cols.contains("last_seen") {
          "last_seen"
        } else {
          "NULL"
        },
      );

      let mut stmt = conn.prepare(&sql)?;
      let rows = stmt.query_map([], |row| {
        Ok(ModelUsageRow {
          session_id: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
          model: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
          billing_provider: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
          billing_base_url: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
          billing_mode: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
          task: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
          api_call_count: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
          input_tokens: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
          output_tokens: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
          cache_read_tokens: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
          cache_write_tokens: row.get::<_, Option<i64>>(10)?.unwrap_or(0),
          reasoning_tokens: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
          estimated_cost_usd: row.get::<_, Option<f64>>(12)?,
          actual_cost_usd: row.get::<_, Option<f64>>(13)?,
          first_seen: row.get::<_, Option<f64>>(14)?,
          last_seen: row.get::<_, Option<f64>>(15)?,
        })
      })?;

      for row in rows {
        let row = match row {
          Ok(value) => value,
          Err(_) => {
            complete = false;
            continue;
          }
        };
        if row.session_id.trim().is_empty() {
          continue;
        }
        covered_sessions.insert(row.session_id.clone());

        let prompt = u64_from_sql(row.input_tokens);
        let raw_output = u64_from_sql(row.output_tokens);
        let reasoning = u64_from_sql(row.reasoning_tokens).min(raw_output);
        let completion = raw_output.saturating_sub(reasoning);
        let cache_read = u64_from_sql(row.cache_read_tokens);
        let cache_write = u64_from_sql(row.cache_write_tokens);
        let has_tokens = prompt > 0 || completion > 0 || reasoning > 0 || cache_read > 0 || cache_write > 0;
        if !has_tokens && row.api_call_count <= 0 {
          continue;
        }
        let calls = u64_from_sql(row.api_call_count).max(1);

        let meta = sessions.get(&row.session_id);
        let is_compaction = row.task == "compression";

        let ts = row
          .last_seen
          .and_then(secs_to_dt)
          .or_else(|| row.first_seen.and_then(secs_to_dt))
          .or_else(|| meta.and_then(|m| m.ended_at).and_then(secs_to_dt))
          .or_else(|| meta.and_then(|m| m.started_at).and_then(secs_to_dt))
          .unwrap_or_else(epoch_zero);

        let provider = non_empty(&row.billing_provider).or_else(|| meta.and_then(|m| m.billing_provider.clone()));
        let raw_model = non_empty(&row.model).or_else(|| meta.and_then(|m| m.model.clone()));
        let raw_mode = non_empty(&row.billing_mode).or_else(|| meta.and_then(|m| m.billing_mode.clone()));
        let (model, mode) = normalize_hermes_model(provider.as_deref(), raw_model, raw_mode);
        let agent = non_empty(&row.task);
        let cost_embedded = select_embedded_cost(row.actual_cost_usd, row.estimated_cost_usd);
        let origin_key = smu_origin_key(
          &row.model,
          &row.billing_provider,
          &row.billing_base_url,
          &row.billing_mode,
          &row.task,
        );

        records.push(ParsedUsageRecord {
          origin_key,
          record: build_usage_record(
            &row.session_id,
            meta,
            provider,
            model,
            mode,
            agent,
            ts,
            prompt,
            completion,
            reasoning,
            cache_read,
            cache_write,
            is_compaction,
            0,
            calls,
            cost_embedded,
          ),
        });
      }
      distribute_session_rounds(&mut records, &user_rounds);
    }

    // Fallback for older Hermes sessions that carry token totals on `sessions`
    // without corresponding `session_model_usage` rows.
    let mut session_ids: Vec<&String> = sessions.keys().collect();
    session_ids.sort_unstable();
    for session_id in session_ids {
      if covered_sessions.contains(session_id) {
        continue;
      }
      let meta = &sessions[session_id];
      let prompt = u64_from_sql(meta.input_tokens);
      let raw_output = u64_from_sql(meta.output_tokens);
      let reasoning = u64_from_sql(meta.reasoning_tokens).min(raw_output);
      let completion = raw_output.saturating_sub(reasoning);
      let cache_read = u64_from_sql(meta.cache_read_tokens);
      let cache_write = u64_from_sql(meta.cache_write_tokens);
      let has_tokens = prompt > 0 || completion > 0 || reasoning > 0 || cache_read > 0 || cache_write > 0;
      if !has_tokens && meta.api_call_count <= 0 {
        continue;
      }
      let calls = u64_from_sql(meta.api_call_count).max(1);
      let rounds = user_rounds
        .get(session_id)
        .copied()
        .filter(|count| *count > 0)
        .unwrap_or(1)
        .min(calls);
      let ts = meta
        .ended_at
        .and_then(secs_to_dt)
        .or_else(|| meta.started_at.and_then(secs_to_dt))
        .unwrap_or_else(epoch_zero);
      let cost_embedded = select_embedded_cost(meta.actual_cost_usd, meta.estimated_cost_usd);
      let (model, mode) = normalize_hermes_model(
        meta.billing_provider.as_deref(),
        meta.model.clone(),
        meta.billing_mode.clone(),
      );

      records.push(ParsedUsageRecord {
        origin_key: "session-aggregate".to_string(),
        record: build_usage_record(
          session_id,
          Some(meta),
          meta.billing_provider.clone(),
          model,
          mode,
          None,
          ts,
          prompt,
          completion,
          reasoning,
          cache_read,
          cache_write,
          false,
          rounds,
          calls,
          cost_embedded,
        ),
      });
    }

    Ok(ParsedUsageFile::new(complete, records))
  }
}

impl UsageSource for HermesSource {
  fn name(&self) -> &'static str {
    "hermes"
  }

  fn collect(&self) -> Result<Vec<UsageRecord>> {
    let mut out = Vec::new();
    for path in self.discover_files() {
      debug!(source = "hermes", file = %path.display(), "processing file");
      if let Ok(Some(records)) = Self::parse_file(&path) {
        debug!(
          source = "hermes",
          file = %path.display(),
          summary = %summarize_records(&records),
          "file summary"
        );
        out.extend(records);
      }
    }
    Ok(out)
  }
}

#[derive(Debug, Default)]
struct SessionMeta {
  session_kind: SessionKind,
  parent_session_id: Option<String>,
  title: Option<String>,
  cwd: Option<String>,
  model: Option<String>,
  billing_provider: Option<String>,
  billing_mode: Option<String>,
  started_at: Option<f64>,
  ended_at: Option<f64>,
  api_call_count: i64,
  input_tokens: i64,
  output_tokens: i64,
  cache_read_tokens: i64,
  cache_write_tokens: i64,
  reasoning_tokens: i64,
  estimated_cost_usd: Option<f64>,
  actual_cost_usd: Option<f64>,
}

struct ModelUsageRow {
  session_id: String,
  model: String,
  billing_provider: String,
  billing_base_url: String,
  billing_mode: String,
  task: String,
  api_call_count: i64,
  input_tokens: i64,
  output_tokens: i64,
  cache_read_tokens: i64,
  cache_write_tokens: i64,
  reasoning_tokens: i64,
  estimated_cost_usd: Option<f64>,
  actual_cost_usd: Option<f64>,
  first_seen: Option<f64>,
  last_seen: Option<f64>,
}

#[allow(clippy::too_many_arguments)]
fn build_usage_record(
  session_id: &str,
  meta: Option<&SessionMeta>,
  provider: Option<String>,
  model: Option<String>,
  mode: Option<String>,
  agent: Option<String>,
  ts: DateTime<Utc>,
  prompt: u64,
  completion: u64,
  reasoning: u64,
  cache_read: u64,
  cache_write: u64,
  is_compaction: bool,
  rounds: u64,
  calls: u64,
  cost_embedded: Option<f64>,
) -> UsageRecord {
  UsageRecord {
    source: Source::Hermes,
    session_id: session_id.to_string(),
    session_kind: meta.map_or(SessionKind::Root, |m| m.session_kind),
    parent_session_id: meta.and_then(|m| m.parent_session_id.clone()),
    session_title: meta.and_then(|m| m.title.clone()),
    project_cwd: meta.and_then(|m| m.cwd.clone()),
    project_name: None,
    provider,
    model,
    service_tier: None,
    ts,
    prompt,
    completion,
    input_bytes: 0,
    output_bytes: 0,
    input_estimated: false,
    output_estimated: false,
    input_bytes_estimated: true,
    output_bytes_estimated: true,
    reasoning,
    cache_read,
    cache_write,
    total_direct: None,
    mode,
    agent,
    is_compaction,
    rounds,
    calls,
    cost_embedded,
  }
}

fn load_sessions(conn: &Connection) -> Result<HashMap<String, SessionMeta>> {
  let cols = table_columns(conn, "sessions")?;
  let sql = format!(
    "SELECT \
       {}, {}, {}, {}, {}, {}, {}, {}, \
       {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
     FROM sessions",
    col_expr(&cols, "id", "''"),
    col_expr(&cols, "source", "''"),
    col_expr(&cols, "parent_session_id", "NULL"),
    col_expr(&cols, "title", "NULL"),
    col_expr(&cols, "cwd", "NULL"),
    col_expr(&cols, "model", "NULL"),
    col_expr(&cols, "billing_provider", "NULL"),
    col_expr(&cols, "billing_mode", "NULL"),
    col_expr(&cols, "started_at", "NULL"),
    col_expr(&cols, "ended_at", "NULL"),
    col_expr(&cols, "api_call_count", "0"),
    col_expr(&cols, "input_tokens", "0"),
    col_expr(&cols, "output_tokens", "0"),
    col_expr(&cols, "cache_read_tokens", "0"),
    col_expr(&cols, "cache_write_tokens", "0"),
    col_expr(&cols, "reasoning_tokens", "0"),
    col_expr(&cols, "estimated_cost_usd", "NULL"),
    col_expr(&cols, "actual_cost_usd", "NULL"),
  );

  let mut stmt = conn.prepare(&sql)?;
  let rows = stmt.query_map([], |row| {
    let id = row.get::<_, Option<String>>(0)?.unwrap_or_default();
    let session_source = row.get::<_, Option<String>>(1)?.unwrap_or_default();
    let parent_session_id = row.get::<_, Option<String>>(2)?.and_then(|value| non_empty(&value));
    let is_subagent = parent_session_id.is_some() || session_source.trim().eq_ignore_ascii_case("subagent");
    let meta = SessionMeta {
      session_kind: if is_subagent {
        SessionKind::SubAgent
      } else {
        SessionKind::Root
      },
      parent_session_id,
      title: row.get::<_, Option<String>>(3)?.and_then(|v| non_empty(&v)),
      cwd: row.get::<_, Option<String>>(4)?.and_then(|v| non_empty(&v)),
      model: row.get::<_, Option<String>>(5)?.and_then(|v| non_empty(&v)),
      billing_provider: row.get::<_, Option<String>>(6)?.and_then(|v| non_empty(&v)),
      billing_mode: row.get::<_, Option<String>>(7)?.and_then(|v| non_empty(&v)),
      started_at: row.get::<_, Option<f64>>(8)?,
      ended_at: row.get::<_, Option<f64>>(9)?,
      api_call_count: row.get::<_, Option<i64>>(10)?.unwrap_or(0),
      input_tokens: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
      output_tokens: row.get::<_, Option<i64>>(12)?.unwrap_or(0),
      cache_read_tokens: row.get::<_, Option<i64>>(13)?.unwrap_or(0),
      cache_write_tokens: row.get::<_, Option<i64>>(14)?.unwrap_or(0),
      reasoning_tokens: row.get::<_, Option<i64>>(15)?.unwrap_or(0),
      estimated_cost_usd: row.get::<_, Option<f64>>(16)?,
      actual_cost_usd: row.get::<_, Option<f64>>(17)?,
    };
    Ok((id, meta))
  })?;

  let mut out = HashMap::new();
  for (id, meta) in rows.flatten() {
    if !id.trim().is_empty() {
      out.insert(id, meta);
    }
  }
  Ok(out)
}

fn load_user_round_counts(conn: &Connection) -> HashMap<String, u64> {
  let Ok(true) = table_exists(conn, "messages") else {
    return HashMap::new();
  };
  let Ok(mut stmt) = conn.prepare("SELECT session_id, COUNT(*) FROM messages WHERE role = 'user' GROUP BY session_id")
  else {
    return HashMap::new();
  };
  let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))) else {
    return HashMap::new();
  };

  let mut counts = HashMap::new();
  for (session_id, count) in rows.flatten() {
    if count > 0 {
      counts.insert(session_id, u64_from_sql(count));
    }
  }
  counts
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
  let exists: i64 = conn.query_row(
    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
    params![table],
    |row| row.get(0),
  )?;
  Ok(exists == 1)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
  let sql = format!("PRAGMA table_info({table})");
  let mut stmt = conn.prepare(&sql)?;
  let columns = stmt
    .query_map([], |row| row.get::<_, String>(1))?
    .filter_map(Result::ok)
    .collect();
  Ok(columns)
}

fn col_expr(cols: &HashSet<String>, name: &str, fallback: &str) -> String {
  if cols.contains(name) {
    name.to_string()
  } else {
    format!("{fallback} AS {name}")
  }
}

fn smu_origin_key(model: &str, provider: &str, base_url: &str, mode: &str, task: &str) -> String {
  format!(
    "smu:{}:{model}:{}:{provider}:{}:{base_url}:{}:{mode}:{}:{task}",
    model.len(),
    provider.len(),
    base_url.len(),
    mode.len(),
    task.len()
  )
}

/// Distribute each session's user round count across its primary (`task == ""`)
/// model-usage rows in proportion to `calls` so multi-model sessions neither
/// assign `rounds > calls` to the first model nor starve subsequent models of
/// rounds.
fn distribute_session_rounds(records: &mut [ParsedUsageRecord], user_rounds: &HashMap<String, u64>) {
  let mut by_session: HashMap<String, Vec<usize>> = HashMap::new();
  for (index, parsed) in records.iter().enumerate() {
    if !parsed.record.is_compaction && parsed.record.agent.is_none() {
      by_session
        .entry(parsed.record.session_id.clone())
        .or_default()
        .push(index);
    }
  }

  for (session_id, indices) in by_session {
    let total_calls: u64 = indices.iter().map(|&idx| records[idx].record.calls).sum();
    if total_calls == 0 {
      continue;
    }
    let target_rounds = user_rounds
      .get(&session_id)
      .copied()
      .filter(|count| *count > 0)
      .unwrap_or(1)
      .min(total_calls);

    let mut assigned_sum = 0u64;
    for &idx in &indices {
      let calls = records[idx].record.calls;
      let share = ((u128::from(target_rounds) * u128::from(calls)) / u128::from(total_calls)) as u64;
      let capped = share.min(calls);
      records[idx].record.rounds = capped;
      assigned_sum += capped;
    }

    let mut remainder = target_rounds.saturating_sub(assigned_sum);
    if remainder > 0 {
      let mut order = indices;
      order.sort_by_key(|&idx| {
        let calls = records[idx].record.calls;
        let rem = (u128::from(target_rounds) * u128::from(calls)) % u128::from(total_calls);
        std::cmp::Reverse((rem, calls))
      });
      for idx in order {
        if remainder == 0 {
          break;
        }
        let spare = records[idx].record.calls.saturating_sub(records[idx].record.rounds);
        if spare > 0 {
          records[idx].record.rounds += 1;
          remainder -= 1;
        }
      }
    }
  }
}

fn select_embedded_cost(actual: Option<f64>, estimated: Option<f64>) -> Option<f64> {
  actual
    .filter(|cost| cost.is_finite() && *cost > 0.0)
    .or_else(|| estimated.filter(|cost| cost.is_finite() && *cost > 0.0))
}

fn secs_to_dt(value: f64) -> Option<DateTime<Utc>> {
  if !value.is_finite() || value <= 0.0 {
    return None;
  }
  if value >= 1e11 {
    return Some(ms_to_dt(value as i64));
  }
  let secs = value.floor() as i64;
  let nanos = ((value - value.floor()) * 1_000_000_000.0)
    .round()
    .clamp(0.0, 999_999_999.0) as u32;
  Utc.timestamp_opt(secs, nanos).single()
}

fn epoch_zero() -> DateTime<Utc> {
  Utc.timestamp_opt(0, 0).single().unwrap_or_else(Utc::now)
}

fn u64_from_sql(value: i64) -> u64 {
  u64::try_from(value).unwrap_or(0)
}

fn non_empty(value: &str) -> Option<String> {
  let trimmed = value.trim();
  (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalize_hermes_model(
  provider: Option<&str>,
  model: Option<String>,
  mode: Option<String>,
) -> (Option<String>, Option<String>) {
  let is_antigravity_route = provider.is_some_and(|p| p.to_ascii_lowercase().starts_with("antigravity"));
  if is_antigravity_route {
    if let Some(raw) = model {
      let (base, effort) = split_effort_suffix(&raw);
      return (Some(base), mode.or(effort));
    }
  }
  (model, mode)
}

fn home_dir() -> Option<PathBuf> {
  std::env::var_os("HOME")
    .or_else(|| std::env::var_os("USERPROFILE"))
    .filter(|value| !value.is_empty())
    .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::{SystemTime, UNIX_EPOCH};

  fn temp_dir(label: &str) -> PathBuf {
    let unique = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .expect("clock after epoch")
      .as_nanos();
    std::env::temp_dir().join(format!("llm-tokei-hermes-{label}-{unique}"))
  }

  #[test]
  fn discovers_root_and_profile_databases_while_skipping_snapshots_and_aux_dbs() {
    let root = temp_dir("discover");
    std::fs::create_dir_all(root.join("profiles").join("alpha")).expect("create alpha profile");
    std::fs::create_dir_all(root.join("profiles").join("beta")).expect("create beta profile");
    std::fs::create_dir_all(root.join("state-snapshots").join("20260826")).expect("create snapshot dir");

    std::fs::write(root.join("state.db"), b"").expect("write root state.db");
    std::fs::write(root.join("kanban.db"), b"").expect("write kanban.db");
    std::fs::write(root.join("profiles").join("alpha").join("state.db"), b"").expect("write alpha state.db");
    std::fs::write(root.join("profiles").join("beta").join("projects.db"), b"").expect("write beta projects.db");
    std::fs::write(root.join("state-snapshots").join("20260826").join("state.db"), b"")
      .expect("write snapshot state.db");

    let discovered = HermesSource::new(root.clone()).discover_files();
    assert_eq!(
      discovered,
      vec![
        root.join("state.db"),
        root.join("profiles").join("alpha").join("state.db"),
      ]
    );

    std::fs::remove_dir_all(root).expect("cleanup temp dir");
  }

  #[test]
  fn separates_reasoning_from_output_and_handles_subagents_compaction_and_legacy_fallback() {
    let root = temp_dir("parse");
    std::fs::create_dir_all(&root).expect("create root");
    let db_path = root.join("state.db");

    {
      let conn = Connection::open(&db_path).expect("create sqlite fixture");
      conn
        .execute_batch(
          "
          CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            source TEXT NOT NULL,
            model TEXT,
            parent_session_id TEXT,
            started_at REAL NOT NULL,
            ended_at REAL,
            input_tokens INTEGER DEFAULT 0,
            output_tokens INTEGER DEFAULT 0,
            cache_read_tokens INTEGER DEFAULT 0,
            cache_write_tokens INTEGER DEFAULT 0,
            reasoning_tokens INTEGER DEFAULT 0,
            cwd TEXT,
            billing_provider TEXT,
            billing_mode TEXT,
            estimated_cost_usd REAL,
            actual_cost_usd REAL,
            title TEXT,
            api_call_count INTEGER DEFAULT 0
          );
          CREATE TABLE session_model_usage (
            session_id TEXT NOT NULL,
            model TEXT NOT NULL,
            billing_provider TEXT NOT NULL DEFAULT '',
            billing_base_url TEXT NOT NULL DEFAULT '',
            billing_mode TEXT NOT NULL DEFAULT '',
            task TEXT NOT NULL DEFAULT '',
            api_call_count INTEGER NOT NULL DEFAULT 0,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_tokens INTEGER NOT NULL DEFAULT 0,
            reasoning_tokens INTEGER NOT NULL DEFAULT 0,
            estimated_cost_usd REAL NOT NULL DEFAULT 0,
            actual_cost_usd REAL NOT NULL DEFAULT 0,
            first_seen REAL,
            last_seen REAL
          );
          CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            role TEXT NOT NULL,
            timestamp REAL NOT NULL
          );
          INSERT INTO sessions VALUES (
            'sess-root', 'tui', 'anthropic/claude-opus-4.8', NULL,
            1780000000.0, 1780000600.0, 1000, 500, 4000, 200, 150,
            '/workspace/app', 'openrouter', 'chat_completions', 1.25, NULL, 'Main session', 3
          );
          INSERT INTO sessions VALUES (
            'sess-child', 'subagent', 'deepseek/deepseek-v4-flash', 'sess-root',
            1780000100.0, 1780000200.0, 300, 80, 0, 0, 20,
            '/workspace/app', 'openrouter', '', 0.05, 0.04, 'Worker', 2
          );
          INSERT INTO messages (session_id, role, timestamp) VALUES
            ('sess-root', 'user', 1780000001.0),
            ('sess-root', 'assistant', 1780000010.0),
            ('sess-root', 'user', 1780000100.0);
          INSERT INTO session_model_usage VALUES (
            'sess-root', 'anthropic/claude-opus-4.8', 'openrouter', '', 'chat_completions', '',
            3, 1000, 500, 4000, 200, 150, 1.25, 0.0, 1780000005.0, 1780000500.0
          );
          INSERT INTO session_model_usage VALUES (
            'sess-root', 'deepseek/deepseek-v4-flash', 'openrouter', '', 'chat_completions', 'compression',
            1, 200, 60, 1000, 0, 0, 0.02, 0.0, 1780000550.0, 1780000560.0
          );
          ",
        )
        .expect("seed fixture");
    }

    let parsed = HermesSource::parse_cache_file(&db_path).expect("parse Hermes db");
    assert!(parsed.complete);
    assert_eq!(parsed.records.len(), 3);

    let main_rec = &parsed.records[0].record;
    assert_eq!(main_rec.source, Source::Hermes);
    assert_eq!(main_rec.session_id, "sess-root");
    assert_eq!(main_rec.session_kind, SessionKind::Root);
    assert_eq!(main_rec.project_cwd.as_deref(), Some("/workspace/app"));
    assert_eq!(main_rec.session_title.as_deref(), Some("Main session"));
    assert_eq!(main_rec.prompt, 1000);
    assert_eq!(main_rec.reasoning, 150);
    assert_eq!(main_rec.completion, 350);
    assert_eq!(main_rec.total(), 5700);
    assert_eq!(main_rec.rounds, 2);
    assert_eq!(main_rec.calls, 3);
    assert!(!main_rec.is_compaction);
    assert_eq!(main_rec.cost_embedded, Some(1.25));

    let comp_rec = &parsed.records[1].record;
    assert!(comp_rec.is_compaction);
    assert_eq!(comp_rec.agent.as_deref(), Some("compression"));
    assert_eq!(comp_rec.rounds, 0);
    assert_eq!(comp_rec.calls, 1);

    let child_rec = &parsed.records[2].record;
    assert_eq!(child_rec.session_id, "sess-child");
    assert_eq!(child_rec.session_kind, SessionKind::SubAgent);
    assert_eq!(child_rec.parent_session_id.as_deref(), Some("sess-root"));
    assert_eq!(child_rec.prompt, 300);
    assert_eq!(child_rec.reasoning, 20);
    assert_eq!(child_rec.completion, 60);
    assert_eq!(child_rec.rounds, 1);
    assert_eq!(child_rec.calls, 2);
    assert_eq!(child_rec.cost_embedded, Some(0.04));

    std::fs::remove_dir_all(root).expect("cleanup temp dir");
  }

  #[test]
  fn distributes_rounds_proportionally_across_multi_model_sessions() {
    let root = temp_dir("multi-model-rounds");
    std::fs::create_dir_all(&root).expect("create root");
    let db_path = root.join("state.db");

    {
      let conn = Connection::open(&db_path).expect("create sqlite fixture");
      conn
        .execute_batch(
          "
          CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL);
          CREATE TABLE session_model_usage (
            session_id TEXT NOT NULL,
            model TEXT NOT NULL,
            task TEXT NOT NULL DEFAULT '',
            api_call_count INTEGER NOT NULL,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL
          );
          CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL, timestamp REAL NOT NULL);
          INSERT INTO sessions VALUES ('s1', 'tui', 1780000000.0);
          INSERT INTO messages VALUES
            (1, 's1', 'user', 1.0), (2, 's1', 'user', 2.0), (3, 's1', 'user', 3.0),
            (4, 's1', 'user', 4.0), (5, 's1', 'user', 5.0);
          INSERT INTO session_model_usage VALUES
            ('s1', 'model-a', '', 2, 100, 20),
            ('s1', 'model-b', '', 8, 800, 160),
            ('s1', 'model-helper', 'title_generation', 1, 50, 10);
          ",
        )
        .expect("seed multi-model fixture");
    }

    let parsed = HermesSource::parse_cache_file(&db_path).expect("parse db");
    assert_eq!(parsed.records.len(), 3);
    assert_eq!(parsed.records[0].record.rounds, 1);
    assert_eq!(parsed.records[0].record.calls, 2);
    assert_eq!(parsed.records[1].record.rounds, 4);
    assert_eq!(parsed.records[1].record.calls, 8);
    assert_eq!(parsed.records[2].record.rounds, 0);

    std::fs::remove_dir_all(root).expect("cleanup temp dir");
  }
}
