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

    // A profile may link to the default store or to another profile. Prefer
    // the first path in discovery order and read each database only once.
    let mut seen = HashSet::new();
    files.retain(|path| {
      #[cfg(unix)]
      let identity = {
        use std::os::unix::fs::MetadataExt;
        path.metadata().map(|meta| (meta.dev(), meta.ino()))
      };
      #[cfg(not(unix))]
      let identity = path.canonicalize();
      identity.map_or(true, |key| seen.insert(key))
    });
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

    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
      .with_context(|| format!("opening Hermes state database {}", path.display()))?;
    db.busy_timeout(Duration::from_millis(1000))?;
    // Keep session totals, route details and user turns on the same SQLite snapshot.
    let conn = db.transaction()?;
    if !table_exists(&conn, "sessions")? {
      return Ok(ParsedUsageFile::new(true, Vec::new()));
    }

    let mut sessions = load_sessions(&conn)?;
    let user_rounds = load_user_round_counts(&conn);

    let mut complete = true;
    let mut records = Vec::new();

    if table_exists(&conn, "session_model_usage")? {
      let cols = table_columns(&conn, "session_model_usage")?;
      let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {} \
         FROM session_model_usage \
         ORDER BY session_id, task <> '', COALESCE(first_seen, last_seen, 0.0), model",
        col_expr(&cols, "session_id", "''"),
        col_expr(&cols, "model", "''"),
        col_expr(&cols, "billing_provider", "''"),
        col_expr(&cols, "billing_base_url", "''"),
        col_expr(&cols, "billing_mode", "''"),
        col_expr(&cols, "task", "''"),
        UsageCounts::columns(&cols),
        col_expr(&cols, "first_seen", "NULL"),
        col_expr(&cols, "last_seen", "NULL"),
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
          usage: UsageCounts::from_row(row)?,
          first_seen: row.get("first_seen")?,
          last_seen: row.get("last_seen")?,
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
        if row.session_id.trim().is_empty() || row.usage.is_empty() {
          continue;
        }
        // Hermes includes per-turn voice routes in the session counters.
        // Separate work such as compression, vision and titles is detail-only.
        if is_session_usage(row.task.trim()) {
          if let Some(session) = sessions.get_mut(&row.session_id) {
            session.usage.subtract(&row.usage);
          }
        }
        let meta = sessions.get(&row.session_id);
        records.push(ParsedUsageRecord {
          origin_key: row.origin_key(),
          record: row.into_record(meta),
        });
      }
    }

    // Older stores and absolute counter updates can have partial or no
    // per-model detail. Attribute only the uncovered usage to the session route.
    let mut remaining: Vec<_> = sessions
      .into_iter()
      .filter(|(_, meta)| !meta.usage.is_empty())
      .collect();
    remaining.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (session_id, meta) in remaining {
      records.push(ParsedUsageRecord {
        origin_key: format!("session-aggregate:{session_id}"),
        record: ModelUsageRow {
          session_id,
          usage: meta.usage,
          ..Default::default()
        }
        .into_record(Some(&meta)),
      });
    }
    distribute_session_rounds(&mut records, &user_rounds);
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
  usage: UsageCounts,
}

#[derive(Debug, Default, Clone, Copy)]
struct UsageCounts {
  calls: u64,
  input: u64,
  output: u64,
  cache_read: u64,
  cache_write: u64,
  reasoning: u64,
  cost: Option<f64>,
}

impl UsageCounts {
  fn columns(cols: &HashSet<String>) -> String {
    [
      "api_call_count",
      "input_tokens",
      "output_tokens",
      "cache_read_tokens",
      "cache_write_tokens",
      "reasoning_tokens",
      "estimated_cost_usd",
      "actual_cost_usd",
    ]
    .iter()
    .map(|name| col_expr(cols, name, "NULL"))
    .collect::<Vec<_>>()
    .join(", ")
  }

  fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
    let count = |name: &str| {
      row
        .get::<_, Option<i64>>(name)
        .map(|v| u64_from_sql(v.unwrap_or_default()))
    };
    let mut usage = Self {
      calls: 0,
      input: count("input_tokens")?,
      output: count("output_tokens")?,
      cache_read: count("cache_read_tokens")?,
      cache_write: count("cache_write_tokens")?,
      reasoning: count("reasoning_tokens")?,
      cost: select_embedded_cost(row.get("actual_cost_usd")?, row.get("estimated_cost_usd")?),
    };
    // Legacy schemas lack a count. A stored zero is meaningful for advisor subtotals.
    usage.calls = match row.get::<_, Option<i64>>("api_call_count")? {
      Some(n) => u64_from_sql(n),
      None => u64::from(usage.has_tokens()),
    };
    Ok(usage)
  }

  fn has_tokens(&self) -> bool {
    self.input > 0 || self.output > 0 || self.cache_read > 0 || self.cache_write > 0
  }

  fn is_empty(&self) -> bool {
    self.calls == 0 && !self.has_tokens() && self.cost.is_none()
  }

  fn subtract(&mut self, detail: &Self) {
    self.calls = self.calls.saturating_sub(detail.calls);
    self.input = self.input.saturating_sub(detail.input);
    self.output = self.output.saturating_sub(detail.output);
    self.cache_read = self.cache_read.saturating_sub(detail.cache_read);
    self.cache_write = self.cache_write.saturating_sub(detail.cache_write);
    self.reasoning = self.reasoning.saturating_sub(detail.reasoning);
    if let Some(cost) = detail.cost {
      // Avoid creating a cost-only record from floating-point cancellation.
      self.cost = self.cost.map(|total| total - cost).filter(|&v| v > 1e-12);
    }
  }
}

fn is_session_usage(task: &str) -> bool {
  matches!(task, "" | "voice_chat")
}

#[derive(Default)]
struct ModelUsageRow {
  session_id: String,
  model: String,
  billing_provider: String,
  billing_base_url: String,
  billing_mode: String,
  task: String,
  usage: UsageCounts,
  first_seen: Option<f64>,
  last_seen: Option<f64>,
}

impl ModelUsageRow {
  fn origin_key(&self) -> String {
    // The entire primary key identifies a row, even across sessions on the same route.
    let mut key = String::from("smu");
    for part in [
      &self.session_id,
      &self.model,
      &self.billing_provider,
      &self.billing_base_url,
      &self.billing_mode,
      &self.task,
    ] {
      use std::fmt::Write;
      write!(key, ":{}:{part}", part.len()).expect("writing to a string");
    }
    key
  }

  fn into_record(self, meta: Option<&SessionMeta>) -> UsageRecord {
    // Counters are cumulative. The start stays fixed as subsequent calls update last_seen.
    let ts = self
      .first_seen
      .and_then(secs_to_dt)
      .or_else(|| meta.and_then(|m| m.started_at).and_then(secs_to_dt))
      .or_else(|| self.last_seen.and_then(secs_to_dt))
      .or_else(|| meta.and_then(|m| m.ended_at).and_then(secs_to_dt))
      .unwrap_or_else(epoch_zero);

    let agent = non_empty(&self.task);
    // Task-specific routes can use a different model or provider than the parent.
    let route = meta.filter(|_| agent.is_none());
    let provider = non_empty(&self.billing_provider).or_else(|| route.and_then(|m| m.billing_provider.clone()));
    let raw_model = non_empty(&self.model).or_else(|| route.and_then(|m| m.model.clone()));
    let raw_mode = non_empty(&self.billing_mode).or_else(|| route.and_then(|m| m.billing_mode.clone()));
    let (model, mode) = normalize_hermes_model(provider.as_deref(), raw_model, raw_mode);
    let reasoning = self.usage.reasoning.min(self.usage.output);
    UsageRecord {
      source: Source::Hermes,
      session_id: self.session_id,
      session_kind: meta.map_or(SessionKind::Root, |m| m.session_kind),
      parent_session_id: meta.and_then(|m| m.parent_session_id.clone()),
      session_title: meta.and_then(|m| m.title.clone()),
      project_cwd: meta.and_then(|m| m.cwd.clone()),
      project_name: None,
      provider,
      model,
      service_tier: None,
      ts,
      prompt: self.usage.input,
      completion: self.usage.output - reasoning,
      input_bytes: 0,
      output_bytes: 0,
      input_estimated: false,
      output_estimated: false,
      input_bytes_estimated: true,
      output_bytes_estimated: true,
      reasoning,
      cache_read: self.usage.cache_read,
      cache_write: self.usage.cache_write,
      total_direct: None,
      mode,
      is_compaction: agent.as_deref() == Some("compression"),
      agent,
      rounds: 0,
      calls: self.usage.calls,
      cost_embedded: self.usage.cost,
    }
  }
}

fn session_lineage(row: &rusqlite::Row<'_>) -> rusqlite::Result<(SessionKind, Option<String>)> {
  let text = |name: &str| row.get_ref(name).map(|value| value.as_str().unwrap_or_default().trim());
  let source = text("source")?;
  let subagent = source.eq_ignore_ascii_case("subagent") || text("created_source")?.eq_ignore_ascii_case("subagent");
  let Some(parent) = non_empty(text("parent_session_id")?) else {
    let kind = if subagent {
      SessionKind::SubAgent
    } else {
      SessionKind::Root
    };
    return Ok((kind, None));
  };

  // A compression continuation can inherit the previous segment's markers.
  // Only a marker naming the immediate parent describes this edge.
  let config = serde_json::from_str::<serde_json::Value>(text("model_config")?).unwrap_or_default();
  let marked = |key: &str| config[key].as_str() == Some(parent.as_str());
  if marked("_branched_from") || marked("_reset_from") {
    return Ok((SessionKind::Root, None));
  }
  if marked("_delegate_from") || subagent || source == "tool" {
    return Ok((SessionKind::SubAgent, Some(parent)));
  }

  // Older stores lack explicit markers. A branch starts after the parent
  // closed, and a reset keeps its non-empty gateway routing key.
  let separate = match text("parent_end_reason")? {
    "compression" => return Ok((SessionKind::Root, Some(parent))),
    "branched" => row
      .get::<_, Option<f64>>("started_at")?
      .zip(row.get::<_, Option<f64>>("parent_ended_at")?)
      .is_some_and(|(start, end)| start >= end),
    "session_reset" | "session_switch" | "idle" | "daily" | "suspended" | "resume_pending_expired" => {
      let key = text("session_key")?;
      !key.is_empty() && key == text("parent_session_key")?
    }
    _ => false,
  };
  Ok(if separate {
    (SessionKind::Root, None)
  } else {
    (SessionKind::SubAgent, Some(parent))
  })
}

fn load_sessions(conn: &Connection) -> Result<HashMap<String, SessionMeta>> {
  let cols = table_columns(conn, "sessions")?;
  let sql = format!(
    "WITH normalized AS (SELECT \
       {}, {}, {}, {}, {}, {}, {}, {}, \
       {}, {}, {}, \
       {}, {}, {}, {} \
     FROM sessions) \
     SELECT child.*, parent.end_reason AS parent_end_reason, parent.ended_at AS parent_ended_at, \
            parent.session_key AS parent_session_key \
     FROM normalized child LEFT JOIN normalized parent ON parent.id = child.parent_session_id",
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
    UsageCounts::columns(&cols),
    col_expr(&cols, "model_config", "NULL"),
    col_expr(&cols, "created_source", "NULL"),
    col_expr(&cols, "end_reason", "NULL"),
    col_expr(&cols, "session_key", "NULL"),
  );

  let mut stmt = conn.prepare(&sql)?;
  let rows = stmt.query_map([], |row| {
    let id = row.get::<_, Option<String>>(0)?.unwrap_or_default();
    let (session_kind, parent_session_id) = session_lineage(row)?;
    let meta = SessionMeta {
      session_kind,
      parent_session_id,
      title: row.get::<_, Option<String>>(3)?.and_then(|v| non_empty(&v)),
      cwd: row.get::<_, Option<String>>(4)?.and_then(|v| non_empty(&v)),
      model: row.get::<_, Option<String>>(5)?.and_then(|v| non_empty(&v)),
      billing_provider: row.get::<_, Option<String>>(6)?.and_then(|v| non_empty(&v)),
      billing_mode: row.get::<_, Option<String>>(7)?.and_then(|v| non_empty(&v)),
      started_at: row.get::<_, Option<f64>>(8)?,
      ended_at: row.get::<_, Option<f64>>(9)?,
      usage: UsageCounts::from_row(row)?,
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

/// Distribute each session's user round count across its primary and voice
/// model-usage rows in proportion to `calls` so multi-model sessions neither
/// assign `rounds > calls` to the first model nor starve subsequent models of
/// rounds.
fn distribute_session_rounds(records: &mut [ParsedUsageRecord], user_rounds: &HashMap<String, u64>) {
  let mut by_session: HashMap<String, Vec<usize>> = HashMap::new();
  for (index, parsed) in records.iter().enumerate() {
    if is_session_usage(parsed.record.agent.as_deref().unwrap_or_default()) {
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

  #[test]
  fn reconciles_primary_and_voice_rows_without_absorbing_auxiliary_work() {
    let root = temp_dir("reconcile");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("state.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
      "CREATE TABLE sessions (
        id TEXT PRIMARY KEY, model TEXT, billing_provider TEXT, billing_mode TEXT,
        started_at REAL, ended_at REAL, api_call_count INTEGER, input_tokens INTEGER,
        output_tokens INTEGER, reasoning_tokens INTEGER, cache_read_tokens INTEGER,
        cache_write_tokens INTEGER, estimated_cost_usd REAL
      );
      CREATE TABLE session_model_usage (
        session_id TEXT, model TEXT, task TEXT, api_call_count INTEGER, input_tokens INTEGER,
        output_tokens INTEGER, reasoning_tokens INTEGER, cache_read_tokens INTEGER,
        cache_write_tokens INTEGER, estimated_cost_usd REAL, first_seen REAL, last_seen REAL
      );
      CREATE TABLE messages (session_id TEXT, role TEXT);
      INSERT INTO messages VALUES ('s', 'user'), ('s','user');
      INSERT INTO sessions VALUES
        ('s', 'main', 'openai', 'chat', 100, 200000, 4, 1200, 340, 60, 100, 50, 1.5);
      INSERT INTO session_model_usage VALUES
        ('s', 'helper', 'compression', 1, 100, 30, 5, 10, 0, 0.2, 130, 140);",
    )
    .unwrap();

    let parse = || HermesSource::parse_cache_file(&path).unwrap().into_usage_records();
    let initial = parse();
    assert_eq!(initial.len(), 2);
    let helper = initial.iter().find(|r| r.is_compaction).unwrap();
    assert_eq!((helper.provider.as_deref(), helper.mode.as_deref()), (None, None));
    assert_eq!((helper.calls, helper.rounds), (1, 0));
    let main = initial.iter().find(|r| !r.is_compaction).unwrap();
    assert_eq!(
      (main.prompt, main.display_output(), main.calls, main.rounds),
      (1200, 340, 4, 2)
    );
    assert_eq!(main.cost_embedded, Some(1.5));
    assert_eq!(main.ts.timestamp(), 100);

    // The route details cover only part of the session counters. The voice
    // route is a user turn, while the advisor subtotal adds no calls.
    db.execute_batch(
      "INSERT INTO session_model_usage VALUES
        ('s', 'second', '', 1, 200, 40, 10, 20, 10, 0.25, 120, 100000),
        ('s', 'voice', 'voice_chat', 1, 300, 50, 10, 30, 10, 0.25, NULL, 150),
        ('s', 'advisor', '', 0, 100, 10, 0, 0, 0, 0, 140, 160);",
    )
    .unwrap();
    let rows = parse();
    let by_model = |name: &str| rows.iter().find(|r| r.model.as_deref() == Some(name)).unwrap();
    let main = by_model("main");
    assert_eq!((main.prompt, main.completion, main.reasoning), (600, 200, 40));
    assert_eq!((main.cache_read, main.cache_write, main.calls), (50, 30, 2));
    assert_eq!(main.cost_embedded, Some(1.0));
    assert_eq!(by_model("second").ts.timestamp(), 120);
    assert_eq!(by_model("voice").ts.timestamp(), 100);
    assert_eq!((by_model("advisor").calls, by_model("advisor").rounds), (0, 0));
    assert_eq!(rows.iter().map(|r| r.calls).sum::<u64>(), 5);
    assert_eq!(rows.iter().map(|r| r.rounds).sum::<u64>(), 2);
    assert_eq!(rows.iter().map(UsageRecord::total).sum::<u64>(), 1830);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn preserves_cost_adjustments_without_inventing_calls() {
    let root = temp_dir("cost-adjustments");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("state.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
      "CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, input_tokens INTEGER, actual_cost_usd REAL);
       CREATE TABLE session_model_usage (session_id TEXT, model TEXT, input_tokens INTEGER, actual_cost_usd REAL);
       INSERT INTO sessions VALUES ('s', 'main', 20, 0.75), ('t', 'main', 20, 0.1 + 0.2);
       INSERT INTO session_model_usage VALUES ('s', 'other', 20, 0.5), ('t', 'other', 20, 0.3);",
    )
    .unwrap();
    drop(db);
    let rows = HermesSource::parse_file(&path).unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    let adjustment = rows.iter().find(|r| r.model.as_deref() == Some("main")).unwrap();
    assert_eq!(adjustment.session_id, "s");
    assert_eq!(adjustment.cost_embedded, Some(0.25));
    assert_eq!((adjustment.total(), adjustment.calls, adjustment.rounds), (0, 0, 0));
    assert_eq!(rows.iter().map(|r| r.calls).sum::<u64>(), 2);
    std::fs::remove_dir_all(root).unwrap();
  }

  #[test]
  fn classifies_hermes_parent_edges_using_current_and_legacy_metadata() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
      r#"
      CREATE TABLE sessions (
        id TEXT PRIMARY KEY, source TEXT, parent_session_id TEXT, model_config TEXT,
        started_at REAL, ended_at REAL, end_reason TEXT, session_key TEXT
      );
      INSERT INTO sessions VALUES
        ('root', 'cli', NULL, NULL, 1, 10, 'compression', NULL),
        ('continuation', 'cli', 'root', NULL, 10, NULL, NULL, NULL),
        ('worker', 'cli', 'root', '{"_delegate_from":"root"}', 3, NULL, NULL, NULL),
        ('other-worker', 'subagent', 'root', NULL, 4, NULL, NULL, NULL),
        ('branch', 'cli', 'root', '{"_branched_from":"root"}', 5, 12, 'compression', NULL),
        ('continued-branch', 'cli', 'branch', '{"_branched_from":"root"}', 12, NULL, NULL, NULL),
        ('reset', 'cli', 'root', '{"_reset_from":"root"}', 11, NULL, NULL, NULL),
        ('old', 'cli', NULL, NULL, 1, 10, 'branched', NULL),
        ('old-branch', 'cli', 'old', 'invalid', 10, NULL, NULL, NULL),
        ('old-worker', 'cli', 'old', NULL, 2, NULL, NULL, NULL),
        ('gateway', 'gateway', NULL, NULL, 1, 10, 'session_reset', 'chat'),
        ('old-reset', 'gateway', 'gateway', NULL, 12, NULL, NULL, 'chat'),
        ('gateway-worker', 'gateway', 'gateway', NULL, 3, NULL, NULL, 'different');
      "#,
    )
    .unwrap();
    let sessions = load_sessions(&db).unwrap();
    for (id, kind, parent) in [
      ("continuation", SessionKind::Root, Some("root")),
      ("worker", SessionKind::SubAgent, Some("root")),
      ("other-worker", SessionKind::SubAgent, Some("root")),
      ("branch", SessionKind::Root, None),
      ("continued-branch", SessionKind::Root, Some("branch")),
      ("reset", SessionKind::Root, None),
      ("old-branch", SessionKind::Root, None),
      ("old-worker", SessionKind::SubAgent, Some("old")),
      ("old-reset", SessionKind::Root, None),
      ("gateway-worker", SessionKind::SubAgent, Some("gateway")),
    ] {
      let meta = &sessions[id];
      assert_eq!(meta.session_kind, kind, "{id}");
      assert_eq!(meta.parent_session_id.as_deref(), parent, "{id}");
    }
  }

  #[cfg(unix)]
  #[test]
  fn linked_profiles_share_one_database() {
    let root = temp_dir("linked-profiles");
    let profiles = root.join("profiles");
    let db = root.join("state.db");
    for name in ["alpha", "beta", "independent"] {
      std::fs::create_dir_all(profiles.join(name)).unwrap();
    }
    std::fs::write(&db, b"").unwrap();
    std::os::unix::fs::symlink(&db, profiles.join("alpha/state.db")).unwrap();
    std::fs::hard_link(&db, profiles.join("beta/state.db")).unwrap();
    let independent = profiles.join("independent/state.db");
    std::fs::write(&independent, b"").unwrap();
    assert_eq!(HermesSource::new(root.clone()).discover_files(), [db, independent]);
    std::fs::remove_dir_all(root).unwrap();
  }
}
