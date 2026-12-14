use crate::model::{ParsedUsageFile, ParsedUsageRecord, SessionKind, Source, UsageRecord};
use crate::sources::{read_jsonl_with_status, summarize_records, JsonlPosition, UsageSource};
use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::debug;

pub struct AntigravitySource {
  pub roots: Vec<PathBuf>,
}

#[derive(Debug, Default, Clone)]
pub struct SummaryMeta {
  pub session_kind: SessionKind,
  pub parent_session_id: Option<String>,
  pub title: Option<String>,
  pub project_cwd: Option<String>,
  pub agent_name: Option<String>,
}

impl AntigravitySource {
  pub fn new(roots: Vec<PathBuf>) -> Self {
    Self { roots }
  }

  pub fn from_override(root: Option<PathBuf>) -> Option<Self> {
    if let Some(root) = root {
      return Some(Self::new(vec![root]));
    }
    if let Some(ag_home) = std::env::var_os("ANTIGRAVITY_HOME").filter(|value| !value.is_empty()) {
      return Some(Self::new(vec![PathBuf::from(ag_home).join("brain")]));
    }
    let gemini = home_dir()?.join(".gemini");
    Some(Self::new(vec![
      gemini.join("antigravity").join("brain"),
      gemini.join("antigravity-cli").join("brain"),
    ]))
  }

  /// Discover compact `transcript.jsonl` files at Antigravity's fixed
  /// `<brain>/<conversation-id>/.system_generated/logs/transcript.jsonl`
  /// depth without walking `<conversation-id>/scratch/` workspaces or
  /// `.system_generated/{steps,tasks,messages,logs/chunks}` trees.
  pub fn discover_files(&self) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen_sessions = HashSet::new();
    let dedupe_across_roots = self.roots.len() > 1;

    for root in &self.roots {
      if !root.exists() {
        continue;
      }
      if root.is_file() {
        files.push(root.clone());
        continue;
      }

      let single_conv = transcript_in_conversation_dir(root);
      let mut root_files = if let Some(transcript) = single_conv {
        vec![transcript]
      } else {
        let brain_dir = root.join("brain");
        if brain_dir.is_dir() {
          discover_brain_dir(&brain_dir)
        } else {
          discover_brain_dir(root)
        }
      };
      root_files.sort_unstable();

      for path in root_files {
        if dedupe_across_roots {
          let session_id = session_id_from_path(&path);
          if !seen_sessions.insert(session_id) {
            continue;
          }
        }
        files.push(path);
      }
    }

    files
  }

  /// Load session titles, workspace directories, and sub-agent parent links
  /// from sibling `conversation_summaries.db` SQLite databases when present.
  pub fn load_summaries(&self) -> HashMap<String, SummaryMeta> {
    let mut db_paths = Vec::new();
    let mut seen_dbs = HashSet::new();

    for root in &self.roots {
      let mut candidates = vec![root.join("conversation_summaries.db")];
      if let Some(parent) = root.parent() {
        candidates.push(parent.join("conversation_summaries.db"));
        if parent.file_name().and_then(|name| name.to_str()) == Some("brain") {
          if let Some(app_dir) = parent.parent() {
            candidates.push(app_dir.join("conversation_summaries.db"));
          }
        }
      }
      for candidate in candidates {
        if candidate.is_file() && seen_dbs.insert(candidate.clone()) {
          db_paths.push(candidate);
        }
      }
    }

    let mut summaries = HashMap::new();
    for db_path in db_paths {
      if let Ok(loaded) = read_summaries_db(&db_path) {
        for (conversation_id, meta) in loaded {
          summaries.entry(conversation_id).or_insert(meta);
        }
      }
    }
    summaries
  }

  pub fn parse_file_with_summaries(
    path: &Path,
    summaries: &HashMap<String, SummaryMeta>,
  ) -> Result<Option<Vec<UsageRecord>>> {
    let records = Self::parse_cache_file_with_summaries(path, summaries)?.into_usage_records();
    Ok((!records.is_empty()).then_some(records))
  }

  #[cfg(test)]
  pub fn parse_cache_file(path: &Path) -> Result<ParsedUsageFile> {
    parse_transcript(path, None)
  }

  pub fn parse_cache_file_with_summaries(
    path: &Path,
    summaries: &HashMap<String, SummaryMeta>,
  ) -> Result<ParsedUsageFile> {
    let session_id = session_id_from_path(path);
    parse_transcript(path, summaries.get(&session_id))
  }
}

pub fn apply_summaries(records: &mut [UsageRecord], summaries: &HashMap<String, SummaryMeta>) {
  if summaries.is_empty() {
    return;
  }
  for record in records {
    let Some(meta) = summaries.get(&record.session_id) else {
      continue;
    };
    record.session_kind = meta.session_kind;
    if meta.parent_session_id.is_some() {
      record.parent_session_id.clone_from(&meta.parent_session_id);
    }
    if meta.title.is_some() {
      record.session_title.clone_from(&meta.title);
    }
    if meta.project_cwd.is_some() {
      record.project_cwd.clone_from(&meta.project_cwd);
    }
    if meta.agent_name.is_some() {
      record.agent.clone_from(&meta.agent_name);
    }
  }
}

impl UsageSource for AntigravitySource {
  fn name(&self) -> &'static str {
    "antigravity"
  }

  fn collect(&self) -> Result<Vec<UsageRecord>> {
    let summaries = self.load_summaries();
    let mut out = Vec::new();
    for path in self.discover_files() {
      debug!(source = "antigravity", file = %path.display(), "processing file");
      if let Ok(Some(records)) = Self::parse_file_with_summaries(&path, &summaries) {
        debug!(
          source = "antigravity",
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

#[derive(Debug, Deserialize)]
struct Line {
  #[serde(default, rename = "type")]
  kind: Option<String>,
  #[serde(default)]
  step_index: Option<u64>,
  #[serde(default)]
  created_at: Option<String>,
  #[serde(default)]
  provider: Option<String>,
  #[serde(default)]
  model: Option<String>,
  #[serde(default)]
  input_tokens: u64,
  #[serde(default)]
  output_tokens: u64,
  #[serde(default)]
  reasoning_tokens: u64,
  #[serde(default)]
  cache_read_tokens: u64,
  #[serde(default)]
  cache_write_tokens: u64,
}

#[derive(Clone, Default)]
struct ModelContext {
  provider: Option<String>,
  model: Option<String>,
  mode: Option<String>,
}

struct PendingStep {
  origin_key: String,
  ts: Option<DateTime<Utc>>,
  context: ModelContext,
  prompt: u64,
  completion: u64,
  reasoning: u64,
  cache_read: u64,
  cache_write: u64,
  is_compaction: bool,
  round_slot: Option<u64>,
}

fn parse_transcript(path: &Path, summary: Option<&SummaryMeta>) -> Result<ParsedUsageFile> {
  let mut pending: Vec<PendingStep> = Vec::new();
  let mut user_rounds: u64 = 0;
  let mut last_context = ModelContext::default();

  let complete = read_jsonl_with_status::<Line, _>(path, |line, position| {
    let Some(kind) = line.kind.as_deref() else {
      return;
    };

    if kind == "USER_INPUT" {
      user_rounds += 1;
      return;
    }

    let is_compaction = match kind {
      "PLANNER_RESPONSE" => false,
      "CHECKPOINT" => true,
      _ => return,
    };

    let reasoning = line.reasoning_tokens.min(line.output_tokens);
    let completion = line.output_tokens.saturating_sub(reasoning);
    let prompt = line.input_tokens;
    let cache_read = line.cache_read_tokens;
    let cache_write = line.cache_write_tokens;
    let has_tokens = prompt > 0 || completion > 0 || reasoning > 0 || cache_read > 0 || cache_write > 0;
    if !has_tokens {
      return;
    }
    let raw_model = line.model.as_deref().map(str::trim).filter(|value| !value.is_empty());

    let explicit_provider = line
      .provider
      .as_deref()
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .map(str::to_string);

    let context = if let Some(raw_model) = raw_model {
      let mut resolved = normalize_antigravity_model(raw_model);
      if explicit_provider.is_some() {
        resolved.provider = explicit_provider;
      }
      if !is_compaction {
        last_context = resolved.clone();
      }
      resolved
    } else if is_compaction {
      let mut inherited = last_context.clone();
      if explicit_provider.is_some() {
        inherited.provider = explicit_provider;
      }
      inherited
    } else {
      ModelContext {
        provider: explicit_provider,
        model: None,
        mode: None,
      }
    };

    let ts = line
      .created_at
      .as_deref()
      .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
      .map(|dt| dt.with_timezone(&Utc));

    pending.push(PendingStep {
      origin_key: origin_key(line.step_index, position),
      ts,
      context,
      prompt,
      completion,
      reasoning,
      cache_read,
      cache_write,
      is_compaction,
      round_slot: (!is_compaction).then(|| user_rounds.max(1)),
    });
  })?;

  if pending.is_empty() {
    return Ok(ParsedUsageFile::new(complete, Vec::new()));
  }

  let session_id = session_id_from_path(path);
  let session_kind = summary.map_or(SessionKind::Root, |meta| meta.session_kind);
  let parent_session_id = summary.and_then(|meta| meta.parent_session_id.clone());
  let session_title = summary.and_then(|meta| meta.title.clone());
  let project_cwd = summary.and_then(|meta| meta.project_cwd.clone());
  let agent_name = summary.and_then(|meta| meta.agent_name.clone());

  let mut last_round_seen: u64 = 0;
  let mut records = Vec::with_capacity(pending.len());

  for step in pending {
    let rounds = match step.round_slot {
      Some(slot) if slot != last_round_seen => {
        last_round_seen = slot;
        1
      }
      _ => 0,
    };
    let ts = step
      .ts
      .unwrap_or_else(|| Utc.timestamp_opt(0, 0).single().unwrap_or_else(Utc::now));

    records.push(ParsedUsageRecord {
      origin_key: step.origin_key,
      record: UsageRecord {
        source: Source::Antigravity,
        session_id: session_id.clone(),
        session_kind,
        parent_session_id: parent_session_id.clone(),
        session_title: session_title.clone(),
        project_cwd: project_cwd.clone(),
        project_name: None,
        provider: step.context.provider,
        model: step.context.model,
        service_tier: None,
        ts,
        prompt: step.prompt,
        completion: step.completion,
        input_bytes: 0,
        output_bytes: 0,
        input_estimated: false,
        output_estimated: false,
        input_bytes_estimated: true,
        output_bytes_estimated: true,
        reasoning: step.reasoning,
        cache_read: step.cache_read,
        cache_write: step.cache_write,
        total_direct: None,
        mode: step.context.mode,
        agent: agent_name.clone(),
        is_compaction: step.is_compaction,
        rounds,
        calls: 1,
        cost_embedded: None,
      },
    });
  }

  if records.iter().all(|parsed| parsed.record.rounds == 0) {
    if let Some(first_planner) = records.iter_mut().find(|parsed| !parsed.record.is_compaction) {
      first_planner.record.rounds = 1;
    }
  }

  Ok(ParsedUsageFile::new(complete, records))
}

fn read_summaries_db(path: &Path) -> Result<HashMap<String, SummaryMeta>> {
  let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
  let _ = conn.busy_timeout(Duration::from_millis(1000));

  let exists: i64 = conn.query_row(
    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
    params!["conversation_summaries"],
    |row| row.get(0),
  )?;
  if exists != 1 {
    return Ok(HashMap::new());
  }

  let mut col_stmt = conn.prepare("PRAGMA table_info(conversation_summaries)")?;
  let cols: HashSet<String> = col_stmt
    .query_map([], |row| row.get::<_, String>(1))?
    .filter_map(Result::ok)
    .collect();

  let col_or = |name: &str, fallback: &str| {
    if cols.contains(name) {
      name.to_string()
    } else {
      format!("{fallback} AS {name}")
    }
  };

  let sql = format!(
    "SELECT {}, {}, {}, {}, {}, {} FROM conversation_summaries",
    col_or("conversation_id", "''"),
    col_or("title", "NULL"),
    col_or("workspace_uris", "NULL"),
    col_or("parent_conversation_id", "NULL"),
    col_or("nesting_depth", "0"),
    col_or("agent_name", "NULL"),
  );

  let mut stmt = conn.prepare(&sql)?;
  let rows = stmt.query_map([], |row| {
    let id = row.get::<_, Option<String>>(0)?.unwrap_or_default();
    let title = row.get::<_, Option<String>>(1)?.and_then(|v| non_empty(&v));
    let workspace_raw = row.get::<_, Option<String>>(2)?.and_then(|v| non_empty(&v));
    let parent_session_id = row.get::<_, Option<String>>(3)?.and_then(|v| non_empty(&v));
    let nesting_depth = row.get::<_, Option<i64>>(4)?.unwrap_or(0);
    let agent_name = row.get::<_, Option<String>>(5)?.and_then(|v| non_empty(&v));

    let is_subagent = parent_session_id.is_some() || nesting_depth > 0;
    let project_cwd = workspace_raw.as_deref().and_then(parse_workspace_uris);

    Ok((
      id,
      SummaryMeta {
        session_kind: if is_subagent {
          SessionKind::SubAgent
        } else {
          SessionKind::Root
        },
        parent_session_id,
        title,
        project_cwd,
        agent_name,
      },
    ))
  })?;

  let mut out = HashMap::new();
  for (id, meta) in rows.flatten() {
    if !id.trim().is_empty() {
      out.insert(id, meta);
    }
  }
  Ok(out)
}

fn parse_workspace_uris(raw: &str) -> Option<String> {
  if let Ok(uris) = serde_json::from_str::<Vec<String>>(raw) {
    for uri in uris {
      if let Some(decoded) = decode_workspace_uri(&uri) {
        return Some(decoded);
      }
    }
    return None;
  }
  decode_workspace_uri(raw)
}

fn decode_workspace_uri(uri: &str) -> Option<String> {
  let trimmed = uri.trim();
  if trimmed.is_empty() {
    return None;
  }
  if let Some(rest) = trimmed.strip_prefix("file://") {
    let decoded = percent_decode(rest);
    (!decoded.is_empty()).then_some(decoded)
  } else {
    Some(trimmed.to_string())
  }
}

fn percent_decode(s: &str) -> String {
  let bytes = s.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'%' && i + 2 < bytes.len() {
      if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
        out.push((high << 4) | low);
        i += 3;
        continue;
      }
    }
    out.push(bytes[i]);
    i += 1;
  }
  String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn hex(byte: u8) -> Option<u8> {
  match byte {
    b'0'..=b'9' => Some(byte - b'0'),
    b'a'..=b'f' => Some(byte - b'a' + 10),
    b'A'..=b'F' => Some(byte - b'A' + 10),
    _ => None,
  }
}

fn non_empty(value: &str) -> Option<String> {
  let trimmed = value.trim();
  (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn origin_key(step_index: Option<u64>, position: JsonlPosition) -> String {
  match step_index {
    Some(step) => format!("step:{step}:offset:{}", position.byte_offset),
    None => format!("offset:{}", position.byte_offset),
  }
}

fn home_dir() -> Option<PathBuf> {
  std::env::var_os("HOME")
    .or_else(|| std::env::var_os("USERPROFILE"))
    .filter(|value| !value.is_empty())
    .map(PathBuf::from)
}

fn transcript_in_conversation_dir(conv_dir: &Path) -> Option<PathBuf> {
  let candidate = conv_dir.join(".system_generated").join("logs").join("transcript.jsonl");
  candidate.is_file().then_some(candidate)
}

fn discover_brain_dir(brain_dir: &Path) -> Vec<PathBuf> {
  let Ok(entries) = std::fs::read_dir(brain_dir) else {
    return Vec::new();
  };
  let mut out = Vec::new();
  for entry in entries.flatten() {
    let Ok(file_type) = entry.file_type() else {
      continue;
    };
    if !file_type.is_dir() {
      continue;
    }
    if let Some(transcript) = transcript_in_conversation_dir(&entry.path()) {
      out.push(transcript);
    }
  }
  out
}

fn session_id_from_path(path: &Path) -> String {
  if let Some(logs_dir) = path.parent() {
    if logs_dir.file_name().and_then(|name| name.to_str()) == Some("logs") {
      if let Some(sys_dir) = logs_dir.parent() {
        if sys_dir.file_name().and_then(|name| name.to_str()) == Some(".system_generated") {
          if let Some(conv_name) = sys_dir
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
          {
            if !conv_name.is_empty() {
              return conv_name.to_string();
            }
          }
        }
      }
    }
    if let Some(parent_name) = logs_dir.file_name().and_then(|name| name.to_str()) {
      if !parent_name.is_empty() && parent_name != "logs" {
        return parent_name.to_string();
      }
    }
  }
  path
    .file_stem()
    .and_then(|stem| stem.to_str())
    .unwrap_or("unknown")
    .to_string()
}

/// Antigravity encodes reasoning effort suffixes (for example `-high`,
/// `-medium`, `-tiered-xhigh`) directly onto planner model slugs. Splitting the
/// suffix restores the canonical vendor model ID for grouping and pricing while
/// preserving the selected mode on the usage record.
pub(crate) fn split_effort_suffix(raw: &str) -> (String, Option<String>) {
  let trimmed = raw.trim();
  let lower = trimmed.to_ascii_lowercase();
  let supports_effort_suffix = matches!(
    infer_provider(&lower),
    Some("google" | "anthropic" | "openai" | "deepseek")
  );
  if supports_effort_suffix {
    for effort in ["xhigh", "high", "medium", "low"] {
      let suffix_len = effort.len() + 1;
      if lower.len() > suffix_len && lower.ends_with(effort) && lower.as_bytes()[lower.len() - suffix_len] == b'-' {
        let stem = &trimmed[..trimmed.len() - suffix_len];
        let stem_lower = &lower[..lower.len() - suffix_len];
        if stem_lower.len() > "-tiered".len() && stem_lower.ends_with("-tiered") {
          let base = &stem[..stem.len() - "-tiered".len()];
          return (base.to_string(), Some(format!("tiered-{effort}")));
        }
        return (stem.to_string(), Some(effort.to_string()));
      }
    }
  }
  (trimmed.to_string(), None)
}

fn normalize_antigravity_model(raw: &str) -> ModelContext {
  let trimmed = raw.trim();
  let lower = trimmed.to_ascii_lowercase();
  let provider = infer_provider(&lower).map(str::to_string);
  let (model, mode) = split_effort_suffix(trimmed);

  ModelContext {
    provider,
    model: Some(model),
    mode,
  }
}

fn infer_provider(lower_model: &str) -> Option<&'static str> {
  if lower_model.starts_with("gemini-") || lower_model.starts_with("gemma-") {
    Some("google")
  } else if lower_model.starts_with("claude-") {
    Some("anthropic")
  } else if lower_model.starts_with("gpt-")
    || lower_model == "o1"
    || lower_model.starts_with("o1-")
    || lower_model == "o3"
    || lower_model.starts_with("o3-")
    || lower_model.starts_with("o4-")
  {
    Some("openai")
  } else if lower_model.starts_with("deepseek-") {
    Some("deepseek")
  } else if lower_model.starts_with("glm-") {
    Some("zai")
  } else if lower_model.starts_with("kimi-") {
    Some("moonshotai")
  } else {
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::{SystemTime, UNIX_EPOCH};

  fn temp_root(label: &str) -> PathBuf {
    let unique = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .expect("clock after epoch")
      .as_nanos();
    std::env::temp_dir().join(format!("llm-tokei-antigravity-{label}-{unique}"))
  }

  #[test]
  fn normalizes_effort_and_tiered_model_slugs_without_touching_mistral_sizes() {
    let carbon = normalize_antigravity_model("gemini-4-carbon-high");
    assert_eq!(carbon.provider.as_deref(), Some("google"));
    assert_eq!(carbon.model.as_deref(), Some("gemini-4-carbon"));
    assert_eq!(carbon.mode.as_deref(), Some("high"));

    let tiered = normalize_antigravity_model("gemini-4-hydrogen-tiered-xhigh");
    assert_eq!(tiered.provider.as_deref(), Some("google"));
    assert_eq!(tiered.model.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(tiered.mode.as_deref(), Some("tiered-xhigh"));

    let claude = normalize_antigravity_model("claude-opus-5-5-medium");
    assert_eq!(claude.provider.as_deref(), Some("anthropic"));
    assert_eq!(claude.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(claude.mode.as_deref(), Some("medium"));

    let mistral = normalize_antigravity_model("mistral-medium");
    assert_eq!(mistral.provider, None);
    assert_eq!(mistral.model.as_deref(), Some("mistral-medium"));
    assert_eq!(mistral.mode, None);

    let placeholder = normalize_antigravity_model("MODEL_PLACEHOLDER_M531");
    assert_eq!(placeholder.provider, None);
    assert_eq!(placeholder.model.as_deref(), Some("MODEL_PLACEHOLDER_M531"));
    assert_eq!(placeholder.mode, None);
  }

  #[test]
  fn discovers_desktop_and_cli_roots_while_deduplicating_and_ignoring_chunks() {
    let root = temp_root("discover");
    let app_brain = root.join("antigravity").join("brain");
    let cli_brain = root.join("antigravity-cli").join("brain");

    let app_logs = app_brain.join("conv-123").join(".system_generated").join("logs");
    let chunks = app_logs.join("chunks").join("transcript");
    std::fs::create_dir_all(&chunks).expect("create app logs tree");
    std::fs::write(app_logs.join("transcript.jsonl"), "{}\n").expect("write compact transcript");
    std::fs::write(app_logs.join("transcript_full.jsonl"), "{}\n").expect("write full transcript");
    std::fs::write(chunks.join("00000000.jsonl"), "{}\n").expect("write chunk");
    std::fs::write(chunks.join("transcript.jsonl"), "{}\n").expect("write chunk named transcript");

    let dup_cli_logs = cli_brain.join("conv-123").join(".system_generated").join("logs");
    let cli_logs = cli_brain.join("conv-cli").join(".system_generated").join("logs");
    let nested_scratch = app_brain
      .join("conv-123")
      .join("scratch")
      .join("nested-fixture")
      .join(".system_generated")
      .join("logs");
    std::fs::create_dir_all(&dup_cli_logs).expect("create duplicate cli logs");
    std::fs::create_dir_all(&cli_logs).expect("create cli logs");
    std::fs::create_dir_all(&nested_scratch).expect("create nested scratch fixture");
    std::fs::write(dup_cli_logs.join("transcript.jsonl"), "{}\n").expect("write duplicate cli transcript");
    std::fs::write(cli_logs.join("transcript.jsonl"), "{}\n").expect("write cli transcript");
    std::fs::write(nested_scratch.join("transcript.jsonl"), "{}\n").expect("write scratch fixture transcript");

    let discovered = AntigravitySource::new(vec![app_brain, cli_brain]).discover_files();
    assert_eq!(
      discovered,
      vec![app_logs.join("transcript.jsonl"), cli_logs.join("transcript.jsonl")]
    );

    std::fs::remove_dir_all(root).expect("cleanup temp root");
  }

  #[test]
  fn enriches_workspace_uri_title_and_subagent_lineage_from_summaries_db() {
    let root = temp_root("summaries");
    let brain = root.join("brain");
    let logs = brain.join("conv-sub").join(".system_generated").join("logs");
    std::fs::create_dir_all(&logs).expect("create logs dir");
    std::fs::write(
      logs.join("transcript.jsonl"),
      r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-01T10:00:05Z","model":"gemini-4-carbon-high","input_tokens":200,"cache_read_tokens":800,"output_tokens":50}"#,
    )
    .expect("write transcript");

    let conn = Connection::open(root.join("conversation_summaries.db")).expect("create summaries db");
    conn
      .execute_batch(
        "
        CREATE TABLE conversation_summaries (
          conversation_id TEXT PRIMARY KEY,
          title TEXT,
          workspace_uris TEXT,
          parent_conversation_id TEXT,
          nesting_depth INTEGER,
          agent_name TEXT
        );
        INSERT INTO conversation_summaries VALUES (
          'conv-sub',
          'Subagent audit',
          '[\"file:///workspace/my%20repo\"]',
          'conv-root',
          1,
          'research'
        );
        ",
      )
      .expect("seed summaries db");
    drop(conn);

    let source = AntigravitySource::new(vec![brain]);
    let records = source.collect().expect("collect antigravity records");
    assert_eq!(records.len(), 1);
    let rec = &records[0];
    assert_eq!(rec.session_kind, SessionKind::SubAgent);
    assert_eq!(rec.parent_session_id.as_deref(), Some("conv-root"));
    assert_eq!(rec.session_title.as_deref(), Some("Subagent audit"));
    assert_eq!(rec.project_cwd.as_deref(), Some("/workspace/my repo"));
    assert_eq!(rec.agent.as_deref(), Some("research"));

    std::fs::remove_dir_all(root).expect("cleanup temp root");
  }

  #[test]
  fn parses_planner_steps_rewound_step_indices_and_compaction_checkpoints() {
    let root = temp_root("parse");
    let logs = root.join("conv-abc").join(".system_generated").join("logs");
    std::fs::create_dir_all(&logs).expect("create logs dir");
    let transcript = logs.join("transcript.jsonl");
    std::fs::write(
      &transcript,
      concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-01T10:00:00Z","content":"hello"}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"2026-12-01T10:00:05Z","model":"gemini-4-carbon-high","input_tokens":500,"cache_read_tokens":2000,"output_tokens":40}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T10:00:12Z","model":"gemini-4-carbon-high","input_tokens":520,"cache_read_tokens":2000,"output_tokens":80}"#,
        "\n",
        r#"{"step_index":2,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-01T10:01:00Z","input_tokens":100,"cache_read_tokens":2500,"output_tokens":300}"#,
        "\n",
        r#"{"step_index":3,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-01T10:02:00Z","content":"follow up"}"#,
        "\n",
        r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T10:02:08Z","model":"claude-opus-5-5-high","input_tokens":300,"cache_read_tokens":400,"cache_write_tokens":50,"output_tokens":120,"reasoning_tokens":20}"#,
        "\n",
      ),
    )
    .expect("write transcript");

    let parsed = AntigravitySource::parse_cache_file(&transcript).expect("parse transcript");
    assert!(parsed.complete);
    assert_eq!(parsed.records.len(), 4);
    assert_ne!(parsed.records[0].origin_key, parsed.records[1].origin_key);

    let first = &parsed.records[0].record;
    assert_eq!(first.session_id, "conv-abc");
    assert_eq!(first.provider.as_deref(), Some("google"));
    assert_eq!(first.model.as_deref(), Some("gemini-4-carbon"));
    assert_eq!(first.mode.as_deref(), Some("high"));
    assert_eq!(first.prompt, 500);
    assert_eq!(first.cache_read, 2000);
    assert_eq!(first.completion, 40);
    assert_eq!(first.rounds, 1);
    assert!(!first.is_compaction);

    let retried = &parsed.records[1].record;
    assert_eq!(retried.rounds, 0);
    assert_eq!(retried.prompt, 520);

    let checkpoint = &parsed.records[2].record;
    assert!(checkpoint.is_compaction);
    assert_eq!(checkpoint.provider.as_deref(), Some("google"));
    assert_eq!(checkpoint.model.as_deref(), Some("gemini-4-carbon"));
    assert_eq!(checkpoint.rounds, 0);
    assert_eq!(checkpoint.completion, 300);

    let fourth = &parsed.records[3].record;
    assert_eq!(fourth.provider.as_deref(), Some("anthropic"));
    assert_eq!(fourth.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(fourth.prompt, 300);
    assert_eq!(fourth.cache_read, 400);
    assert_eq!(fourth.cache_write, 50);
    assert_eq!(fourth.reasoning, 20);
    assert_eq!(fourth.completion, 100);
    assert_eq!(fourth.rounds, 1);

    std::fs::remove_dir_all(root).expect("cleanup temp root");
  }

  #[test]
  fn partial_trailing_json_line_keeps_valid_records_and_marks_incomplete() {
    let root = temp_root("incomplete");
    let logs = root.join("conv-partial").join(".system_generated").join("logs");
    std::fs::create_dir_all(&logs).expect("create logs dir");
    let transcript = logs.join("transcript.jsonl");
    std::fs::write(
      &transcript,
      concat!(
        r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-01T10:00:05Z","model":"gemini-4-neon-high","input_tokens":100,"cache_read_tokens":50,"output_tokens":25}"#,
        "\n",
        r#"{"step_index":2,"type":"PLANNER_RESPONSE","broken_json"#,
      ),
    )
    .expect("write partial transcript");

    let parsed = AntigravitySource::parse_cache_file(&transcript).expect("parse partial transcript");
    assert!(!parsed.complete);
    assert_eq!(parsed.records.len(), 1);
    assert_eq!(parsed.records[0].record.rounds, 1);

    std::fs::remove_dir_all(root).expect("cleanup temp root");
  }
}
