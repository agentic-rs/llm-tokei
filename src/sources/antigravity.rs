use crate::model::{ParsedUsageFile, ParsedUsageRecord, SessionKind, Source, UsageRecord};
use crate::sources::{read_jsonl_with_status, summarize_records, JsonlPosition, UsageSource};
use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};
use tracing::debug;
use walkdir::WalkDir;

pub struct AntigravitySource {
  pub root: PathBuf,
}

impl AntigravitySource {
  pub fn new(root: PathBuf) -> Self {
    Self { root }
  }

  pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("ANTIGRAVITY_HOME")
      .filter(|value| !value.is_empty())
      .map(PathBuf::from)
      .or_else(|| home_dir().map(|home| home.join(".gemini").join("antigravity")))?;
    Some(base.join("brain"))
  }

  pub fn discover_files(&self) -> Vec<PathBuf> {
    if !self.root.exists() {
      return Vec::new();
    }
    if self.root.is_file() {
      return vec![self.root.clone()];
    }

    let mut files: Vec<PathBuf> = WalkDir::new(&self.root)
      .follow_links(false)
      .into_iter()
      .filter_map(Result::ok)
      .filter(|entry| entry.file_type().is_file())
      .filter_map(|entry| {
        let path = entry.path();
        if path.file_name().and_then(|name| name.to_str()) != Some("transcript.jsonl") {
          return None;
        }
        if is_inside_chunks_dir(&self.root, path) {
          return None;
        }
        Some(path.to_path_buf())
      })
      .collect();
    files.sort_unstable();
    files
  }

  pub fn parse_file(path: &Path) -> Result<Option<Vec<UsageRecord>>> {
    let records = Self::parse_cache_file(path)?.into_usage_records();
    Ok((!records.is_empty()).then_some(records))
  }

  pub fn parse_cache_file(path: &Path) -> Result<ParsedUsageFile> {
    parse_transcript(path)
  }
}

impl UsageSource for AntigravitySource {
  fn name(&self) -> &'static str {
    "antigravity"
  }

  fn collect(&self) -> Result<Vec<UsageRecord>> {
    let mut out = Vec::new();
    for path in self.discover_files() {
      debug!(source = "antigravity", file = %path.display(), "processing file");
      if let Ok(Some(records)) = Self::parse_file(&path) {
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

fn parse_transcript(path: &Path) -> Result<ParsedUsageFile> {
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
    let raw_model = line.model.as_deref().map(str::trim).filter(|value| !value.is_empty());

    if is_compaction && !has_tokens {
      return;
    }
    if !has_tokens && raw_model.is_none() {
      return;
    }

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
        session_kind: SessionKind::Root,
        parent_session_id: None,
        session_title: None,
        project_cwd: None,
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
        agent: None,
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

fn is_inside_chunks_dir(root: &Path, path: &Path) -> bool {
  let rel = path.strip_prefix(root).unwrap_or(path);
  rel
    .parent()
    .into_iter()
    .flat_map(Path::components)
    .any(|component| component == Component::Normal("chunks".as_ref()))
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
  fn discovers_conversation_transcripts_and_ignores_chunks_and_full_copies() {
    let root = temp_root("discover");
    let logs = root.join("conv-123").join(".system_generated").join("logs");
    let chunks = logs.join("chunks").join("transcript");
    std::fs::create_dir_all(&chunks).expect("create logs tree");
    std::fs::write(logs.join("transcript.jsonl"), "{}\n").expect("write compact transcript");
    std::fs::write(logs.join("transcript_full.jsonl"), "{}\n").expect("write full transcript");
    std::fs::write(chunks.join("00000000.jsonl"), "{}\n").expect("write chunk");
    std::fs::write(chunks.join("transcript.jsonl"), "{}\n").expect("write chunk named transcript");

    let discovered = AntigravitySource::new(root.clone()).discover_files();
    assert_eq!(discovered, vec![logs.join("transcript.jsonl")]);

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
