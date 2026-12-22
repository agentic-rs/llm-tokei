use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use flate2::read::GzDecoder;
use indicatif::{HumanBytes, ProgressBar, ProgressFinish, ProgressStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model_name::norm;
use crate::pricing::Price;

const MANIFEST_URL: &str = "https://agentic.tokn-ai.dev/llm-tokei/models/manifest.json";
const CACHE_DIRECTORY: &str = "llm-tokei.models";
const CACHE_MANIFEST: &str = "manifest.json";
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const BUNDLED_MANIFEST: &[u8] = include_bytes!("../data/model-data/manifest.json");
const BUNDLED_PRICES_GZIP: &[u8] = include_bytes!("../data/model-data/changes.csv.gz");
const BUNDLED_FAMILIES_GZIP: &[u8] = include_bytes!("../data/model-data/families.csv.gz");

#[derive(Debug, Clone, Deserialize, Serialize)]
struct ModelsManifest {
  schema_version: u32,
  generated_at: DateTime<Utc>,
  source_repository: String,
  source_ref: String,
  source_commit_sha: String,
  prices: CsvArtifact,
  families: CsvArtifact,
  // Keep the publisher's revision metadata when storing local paths.
  #[serde(flatten)]
  metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct CsvArtifact {
  path: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  dated_path: Option<String>,
  latest_path: String,
  bytes: usize,
  sha256: String,
}

impl CsvArtifact {
  fn download_path(&self) -> &str {
    self.dated_path.as_deref().unwrap_or(&self.path)
  }

  fn dated_filename(&self, generated_at: DateTime<Utc>) -> String {
    let name = self.latest_path.trim_end_matches(".csv");
    format!("{name}.{}.{:.12}.csv", generated_at.date_naive(), self.sha256)
  }
}

#[derive(Debug, Clone)]
pub struct FamilyRoute {
  pub canonical_name: String,
  pub model: String,
  pub provider: String,
}

#[derive(Debug, Clone, Default)]
pub struct HistoricalPrices {
  routes: BTreeMap<(String, String), Vec<PriceEvent>>,
}

#[derive(Debug, Clone)]
struct PriceEvent {
  price: Price,
  sequence: u64,
  ts: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct PriceCsvRow {
  op: String,
  ts: DateTime<Utc>,
  sequence: u64,
  provider: String,
  model: String,
  input: Option<f64>,
  output: Option<f64>,
  reasoning: Option<f64>,
  cache_read: Option<f64>,
  cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct FamilyCsvRow {
  provider: String,
  model: String,
  canonical_name: String,
}

#[derive(Debug)]
pub struct CachedModelData {
  pub families: Vec<FamilyRoute>,
  pub prices: HistoricalPrices,
}

impl CachedModelData {
  #[cfg(test)]
  pub fn load_bundled() -> Result<Self> {
    let manifest = parse_manifest(BUNDLED_MANIFEST, "bundled model data manifest")?;
    Self::load_bundled_from_manifest(&manifest)
  }

  pub fn load_freshest() -> Result<Self> {
    let bundled_manifest = parse_manifest(BUNDLED_MANIFEST, "bundled model data manifest")?;
    match Self::load_cached_if_newer(&bundled_manifest) {
      Ok(Some(cached)) => Ok(cached),
      Ok(None) => Self::load_bundled_from_manifest(&bundled_manifest),
      Err(error) => {
        tracing::warn!(%error, "ignoring invalid model data cache");
        Self::load_bundled_from_manifest(&bundled_manifest)
      }
    }
  }

  fn load_bundled_from_manifest(manifest: &ModelsManifest) -> Result<Self> {
    let prices = decompress_artifact(BUNDLED_PRICES_GZIP, &manifest.prices)?;
    let families = decompress_artifact(BUNDLED_FAMILIES_GZIP, &manifest.families)?;
    Self::from_artifacts(manifest, &prices, &families)
  }

  fn load_cached_if_newer(bundled_manifest: &ModelsManifest) -> Result<Option<Self>> {
    let Some(directory) = cached_model_data_path() else {
      return Ok(None);
    };
    let manifest_path = directory.join(CACHE_MANIFEST);
    if !manifest_path.exists() {
      return Ok(None);
    }
    let manifest_bytes =
      std::fs::read(&manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest = parse_manifest(&manifest_bytes, &manifest_path.display().to_string())?;
    if !should_use_cached(&manifest, bundled_manifest) {
      return Ok(None);
    }

    let prices = read_artifact(&directory, &manifest.prices)?;
    let families = read_artifact(&directory, &manifest.families)?;
    Ok(Some(Self::from_artifacts(&manifest, &prices, &families)?))
  }

  fn from_artifacts(manifest: &ModelsManifest, prices: &[u8], families: &[u8]) -> Result<Self> {
    verify_artifact(&manifest.prices, prices)?;
    verify_artifact(&manifest.families, families)?;
    Ok(Self {
      prices: HistoricalPrices::from_csv(prices)?,
      families: parse_families(families)?,
    })
  }
}

impl HistoricalPrices {
  pub(crate) fn from_csv(bytes: &[u8]) -> Result<Self> {
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(bytes);
    let mut routes: BTreeMap<(String, String), Vec<PriceEvent>> = BTreeMap::new();
    for row in reader.deserialize::<PriceCsvRow>() {
      let row = row.context("parsing historical prices CSV")?;
      match row.op.as_str() {
        "delete" => continue,
        "upsert" => {}
        other => bail!("historical prices CSV has unsupported operation {other:?}"),
      }
      let key = (norm(&row.provider), norm(&row.model));
      routes.entry(key).or_default().push(PriceEvent {
        price: Price {
          input: row.input.unwrap_or(0.0),
          output: row.output.unwrap_or(0.0),
          reasoning: row.reasoning,
          cache_read: row.cache_read.unwrap_or(0.0),
          cache_write: row.cache_write,
        },
        sequence: row.sequence,
        ts: row.ts,
      });
    }
    for events in routes.values_mut() {
      events.sort_by_key(|event| (event.ts, event.sequence));
    }
    Ok(Self { routes })
  }

  pub fn lookup(&self, provider: &str, model: &str, ts: DateTime<Utc>) -> Option<&Price> {
    let events = self.routes.get(&(norm(provider), norm(model)))?;
    let index = events.partition_point(|event| event.ts <= ts);
    events
      .get(index.saturating_sub(1))
      .or_else(|| events.first())
      .map(|event| &event.price)
  }
}

pub fn cached_model_data_path() -> Option<PathBuf> {
  std::env::var_os("XDG_CACHE_HOME")
    .map(PathBuf::from)
    .or_else(|| {
      std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|path| path.join(".cache"))
    })
    .map(|base| base.join(CACHE_DIRECTORY))
}

pub fn update_cached_model_data() -> Result<PathBuf> {
  let directory = cached_model_data_path().context("cannot determine cache directory")?;
  let agent = http_config(DOWNLOAD_IDLE_TIMEOUT).build().new_agent();
  let manifest_bytes = fetch(&agent, MANIFEST_URL, CACHE_MANIFEST, None)?;
  let mut manifest = parse_manifest(&manifest_bytes, "model data manifest")?;

  let base_url = MANIFEST_URL
    .strip_suffix(CACHE_MANIFEST)
    .context("model data manifest URL is invalid")?;
  let prices = fetch_artifact(&agent, base_url, &mut manifest.prices, manifest.generated_at)?;
  let families = fetch_artifact(&agent, base_url, &mut manifest.families, manifest.generated_at)?;

  CachedModelData::from_artifacts(&manifest, &prices, &families)?;

  std::fs::create_dir_all(&directory).with_context(|| format!("creating {}", directory.display()))?;
  write_artifact(&directory, &manifest.prices.path, &prices)?;
  write_artifact(&directory, &manifest.families.path, &families)?;
  let manifest_path = directory.join(CACHE_MANIFEST);
  write_atomic(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)?;
  remove_stale_artifacts(&directory, &manifest)?;
  Ok(manifest_path)
}

fn parse_families(bytes: &[u8]) -> Result<Vec<FamilyRoute>> {
  let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(bytes);
  let mut families = Vec::new();
  for row in reader.deserialize::<FamilyCsvRow>() {
    let row = row.context("parsing model families CSV")?;
    if row.canonical_name.trim().is_empty() {
      continue;
    }
    families.push(FamilyRoute {
      canonical_name: norm(&row.canonical_name),
      model: norm(&row.model),
      provider: norm(&row.provider),
    });
  }
  Ok(families)
}

fn parse_manifest(bytes: &[u8], description: &str) -> Result<ModelsManifest> {
  let manifest = serde_json::from_slice(bytes).with_context(|| format!("parsing {description}"))?;
  validate_manifest(&manifest)?;
  Ok(manifest)
}

fn decompress_artifact(bytes: &[u8], artifact: &CsvArtifact) -> Result<Vec<u8>> {
  let limit = artifact.bytes.saturating_add(1) as u64;
  let mut decoder = GzDecoder::new(bytes).take(limit);
  let mut decompressed = Vec::with_capacity(artifact.bytes);
  decoder
    .read_to_end(&mut decompressed)
    .with_context(|| format!("decompressing {}", artifact.latest_path))?;
  Ok(decompressed)
}

fn validate_manifest(manifest: &ModelsManifest) -> Result<()> {
  if manifest.schema_version != 2 {
    bail!("unsupported model data manifest schema {}", manifest.schema_version);
  }
  if manifest.source_repository != "https://github.com/anomalyco/models.dev" {
    bail!("model data manifest source repository changed");
  }
  if manifest.source_ref != "dev" {
    bail!("model data manifest source ref changed");
  }
  if !is_hex(&manifest.source_commit_sha, 40, 64) {
    bail!("model data manifest source commit is invalid");
  }
  validate_artifact("changes", &manifest.prices, manifest.generated_at)?;
  validate_artifact("families", &manifest.families, manifest.generated_at)?;
  Ok(())
}

fn should_use_cached(candidate: &ModelsManifest, bundled: &ModelsManifest) -> bool {
  let artifacts_match =
    candidate.prices.sha256 == bundled.prices.sha256 && candidate.families.sha256 == bundled.families.sha256;
  !artifacts_match && candidate.generated_at > bundled.generated_at
}

fn validate_artifact(name: &str, artifact: &CsvArtifact, generated_at: DateTime<Utc>) -> Result<()> {
  if artifact.bytes > MAX_ARTIFACT_BYTES {
    bail!("{name} CSV exceeds the {MAX_ARTIFACT_BYTES}-byte safety limit");
  }
  if !is_hex(&artifact.sha256, 64, 64) {
    bail!("{name} CSV checksum is invalid");
  }
  if artifact.latest_path != format!("{name}.csv") {
    bail!("{name} CSV shortcut path is invalid");
  }
  let dated = artifact.dated_filename(generated_at);
  if artifact.path != format!("{name}.{}.csv", artifact.sha256) && artifact.path != dated {
    bail!("{name} CSV path does not match its date and checksum");
  }
  if artifact.dated_path.as_ref().is_some_and(|path| path != &dated) {
    bail!("{name} CSV dated path does not match its date and checksum");
  }
  Ok(())
}

fn read_artifact(directory: &Path, artifact: &CsvArtifact) -> Result<Vec<u8>> {
  let path = directory.join(&artifact.path);
  std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
}

fn fetch_artifact(
  agent: &ureq::Agent,
  base_url: &str,
  artifact: &mut CsvArtifact,
  generated_at: DateTime<Utc>,
) -> Result<Vec<u8>> {
  let url = format!("{base_url}{}", artifact.download_path());
  let filename = artifact.dated_filename(generated_at);
  let bytes = fetch(agent, &url, &filename, Some(artifact.bytes))?;
  // The cache stores just one file, even when the publisher offers both URLs.
  artifact.path = filename;
  artifact.dated_path = None;
  Ok(bytes)
}

fn fetch(agent: &ureq::Agent, url: &str, filename: &str, expected: Option<usize>) -> Result<Vec<u8>> {
  let progress = download_progress(filename, expected);
  let mut response = agent
    .get(url)
    .call()
    .with_context(|| format!("requesting {filename}"))?;
  // Apply the limit to decoded bytes so it also covers gzip responses.
  let limit = expected.unwrap_or(MAX_MANIFEST_BYTES);
  let reader = response.body_mut().as_reader().take(limit as u64 + 1);
  let mut bytes = Vec::new();
  progress
    .wrap_read(reader)
    .read_to_end(&mut bytes)
    .map_err(ureq::Error::from)
    .with_context(|| format!("downloading {filename} ({} received)", HumanBytes(bytes.len() as u64)))?;
  if bytes.len() > limit {
    bail!("{filename} exceeds the {limit}-byte download limit");
  }
  progress.finish_and_clear();
  Ok(bytes)
}

fn download_progress(filename: &str, expected: Option<usize>) -> ProgressBar {
  let (bar, template) = match expected {
    Some(bytes) => (
      ProgressBar::new(bytes as u64),
      "{spinner} Downloading {msg}\n  {wide_bar} {percent:>3}% {bytes}/{total_bytes} {bytes_per_sec}",
    ),
    None => (ProgressBar::new_spinner(), "{spinner} Downloading {msg} {bytes}"),
  };
  let bar = bar
    .with_finish(ProgressFinish::AndClear)
    .with_style(ProgressStyle::with_template(template).expect("valid download progress template"))
    .with_message(filename.to_owned());
  if bar.is_hidden() {
    let size = expected
      .map(|bytes| format!(" ({})", HumanBytes(bytes as u64)))
      .unwrap_or_default();
    eprintln!("Downloading {filename}{size}");
  } else {
    bar.enable_steady_tick(Duration::from_millis(100));
  }
  bar
}

fn verify_artifact(artifact: &CsvArtifact, bytes: &[u8]) -> Result<()> {
  if bytes.len() != artifact.bytes {
    bail!(
      "{} size mismatch: expected {}, received {}",
      artifact.path,
      artifact.bytes,
      bytes.len()
    );
  }
  let checksum = format!("{:x}", Sha256::digest(bytes));
  if checksum != artifact.sha256 {
    bail!("{} checksum mismatch", artifact.path);
  }
  Ok(())
}

fn write_artifact(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
  let path = directory.join(name);
  if path.exists() {
    let existing = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    if existing == bytes {
      return Ok(());
    }
  }
  write_atomic(&path, bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
  let temp = path.with_extension("tmp");
  std::fs::write(&temp, bytes).with_context(|| format!("writing {}", temp.display()))?;
  match std::fs::rename(&temp, path) {
    Ok(()) => Ok(()),
    Err(_) if path.exists() => {
      std::fs::remove_file(path).with_context(|| format!("replacing {}", path.display()))?;
      std::fs::rename(&temp, path).with_context(|| format!("renaming {} to {}", temp.display(), path.display()))
    }
    Err(error) => Err(error).with_context(|| format!("renaming {} to {}", temp.display(), path.display())),
  }
}

fn remove_stale_artifacts(directory: &Path, manifest: &ModelsManifest) -> Result<()> {
  let keep = [&manifest.prices.path, &manifest.families.path];
  for entry in std::fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))? {
    let entry = entry?;
    let name = entry.file_name();
    let name = name.to_string_lossy();
    let generated_artifact = (name.starts_with("changes.") || name.starts_with("families.")) && name.ends_with(".csv");
    if generated_artifact && !keep.iter().any(|current| current.as_str() == name) {
      std::fs::remove_file(entry.path()).with_context(|| format!("removing {}", entry.path().display()))?;
    }
  }
  Ok(())
}

fn http_config(window: Duration) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
  ureq::Agent::config_builder()
    .timeout_resolve(Some(window))
    .timeout_connect(Some(window))
    // In ureq 3.3 the send deadline also bounds the wait for headers. Setting
    // recv_response would additionally cap the whole body after headers arrive.
    .timeout_send_request(Some(window))
    .timeout_recv_body(Some(window))
}

fn is_hex(value: &str, minimum: usize, maximum: usize) -> bool {
  (minimum..=maximum).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::TimeZone;
  use std::io::{BufRead, BufReader, Write};
  use std::net::{Ipv4Addr, TcpListener};
  use std::thread;

  const HISTORY: &str = "\
op,ts,commit_sha,sequence,provider,model,input,output,reasoning,cache_read,cache_write,input_audio,output_audio
upsert,2025-06-01T00:00:00Z,aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa,1,openai,gpt-test,1,2,,0.1,,,
delete,2025-07-01T00:00:00Z,bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb,2,openai,gpt-test,,,,,,,,
upsert,2025-08-01T00:00:00Z,cccccccccccccccccccccccccccccccccccccccc,3,openai,gpt-test,3,4,,0.3,,,
";

  #[test]
  fn bundled_artifacts_match_their_manifest_and_parse() {
    let data = CachedModelData::load_bundled().unwrap();
    assert!(data.prices.routes.len() > 1_000);
    assert!(data.families.len() > 1_000);
    assert!(data
      .families
      .iter()
      .any(|route| route.provider == "openai" && route.canonical_name == "gpt-5"));
  }

  #[test]
  fn dated_paths_must_match_the_utc_day_and_digest_of_each_artifact() {
    let mut manifest = parse_manifest(BUNDLED_MANIFEST, "test manifest").unwrap();
    manifest.generated_at = "2026-07-27T20:00:00-04:00".parse().unwrap();
    manifest.prices.sha256 = "a".repeat(64);
    manifest.prices.path = format!("changes.{}.csv", manifest.prices.sha256);
    let dated = format!("changes.2026-07-28.{:.12}.csv", manifest.prices.sha256);
    manifest.prices.dated_path = Some(dated.clone());
    manifest.families.dated_path = None;
    manifest.families.path = format!("families.2026-07-28.{:.12}.csv", manifest.families.sha256);
    validate_manifest(&manifest).unwrap();
    assert_eq!(manifest.prices.download_path(), dated);

    for invalid in [
      format!("../{dated}"),
      dated.replace("07-28", "07-27"),
      "changes.2026-07-28.deadbeef0000.csv".into(),
    ] {
      manifest.prices.dated_path = Some(invalid);
      assert!(validate_manifest(&manifest).is_err());
    }
  }

  fn serve_in_chunks(pause: Duration) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      let mut lines = BufReader::new(&stream).lines();
      let request = lines.next().unwrap().unwrap();
      for line in lines {
        if line.unwrap().is_empty() {
          break;
        }
      }
      stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\na")
        .unwrap();
      for byte in b"bcde" {
        thread::sleep(pause);
        if stream.write_all(&[*byte]).is_err() {
          break;
        }
      }
      request
    });
    (base_url, server)
  }

  #[test]
  fn both_download_urls_produce_the_same_dated_cache_path() {
    let agent = http_config(DOWNLOAD_IDLE_TIMEOUT).proxy(None).build().new_agent();
    let sha256 = format!("{:x}", Sha256::digest(b"abcde"));
    let legacy = format!("changes.{sha256}.csv");
    let dated = format!("changes.2026-07-28.{sha256:.12}.csv");
    for dated_path in [None, Some(dated.clone())] {
      let expected_url = dated_path.as_ref().unwrap_or(&legacy);
      let request = format!("GET /{expected_url} HTTP/1.1");
      let mut artifact = CsvArtifact {
        path: legacy.clone(),
        dated_path,
        latest_path: "changes.csv".into(),
        bytes: 5,
        sha256: sha256.clone(),
      };
      let generated_at = "2026-07-28T00:00:00Z".parse().unwrap();
      let (base_url, server) = serve_in_chunks(Duration::ZERO);
      let bytes = fetch_artifact(&agent, &base_url, &mut artifact, generated_at).unwrap();
      assert_eq!(server.join().unwrap(), request);
      assert_eq!(artifact.path, dated);
      assert!(artifact.dated_path.is_none());
      validate_artifact("changes", &artifact, generated_at).unwrap();
      verify_artifact(&artifact, &bytes).unwrap();
    }
  }

  fn download_in_chunks(window: Duration, pause: Duration) -> Result<Vec<u8>> {
    let (base_url, server) = serve_in_chunks(pause);
    let agent = http_config(window).proxy(None).build().new_agent();
    let result = fetch(&agent, &format!("{base_url}changes.csv"), "changes.csv", Some(5));
    server.join().unwrap();
    result
  }

  #[test]
  fn active_download_can_span_multiple_timeout_windows() {
    let bytes = download_in_chunks(Duration::from_millis(400), Duration::from_millis(150)).unwrap();
    assert_eq!(bytes, b"abcde");
  }

  #[test]
  fn stalled_download_reports_file_and_partial_progress() {
    let error = download_in_chunks(Duration::from_millis(100), Duration::from_millis(400)).unwrap_err();
    assert!(error.to_string().contains("changes.csv (1 B received)"), "{error:#}");
    assert!(matches!(
      error.downcast_ref::<ureq::Error>(),
      Some(ureq::Error::Timeout(ureq::Timeout::RecvBody))
    ));
  }

  #[test]
  fn cache_must_differ_and_be_newer_than_bundled_manifest() {
    let bundled = parse_manifest(BUNDLED_MANIFEST, "bundled model data manifest").unwrap();
    let mut cached = bundled.clone();

    cached.generated_at = bundled.generated_at + chrono::Duration::seconds(1);
    assert!(!should_use_cached(&cached, &bundled));

    cached.prices.sha256 = "b".repeat(64);
    cached.generated_at = bundled.generated_at - chrono::Duration::seconds(1);
    assert!(!should_use_cached(&cached, &bundled));

    cached.generated_at = bundled.generated_at;
    assert!(!should_use_cached(&cached, &bundled));

    cached.generated_at = bundled.generated_at + chrono::Duration::seconds(1);
    assert!(should_use_cached(&cached, &bundled));
  }

  #[test]
  fn historical_lookup_uses_first_price_before_history() {
    let history = HistoricalPrices::from_csv(HISTORY.as_bytes()).unwrap();
    let ts = Utc.with_ymd_and_hms(2025, 5, 1, 0, 0, 0).unwrap();
    assert_eq!(history.lookup("openai", "gpt-test", ts).unwrap().input, 1.0);
  }

  #[test]
  fn historical_lookup_carries_price_across_delete() {
    let history = HistoricalPrices::from_csv(HISTORY.as_bytes()).unwrap();
    let ts = Utc.with_ymd_and_hms(2025, 7, 15, 0, 0, 0).unwrap();
    assert_eq!(history.lookup("openai", "gpt-test", ts).unwrap().input, 1.0);
  }

  #[test]
  fn historical_lookup_uses_new_price_after_reappearance() {
    let history = HistoricalPrices::from_csv(HISTORY.as_bytes()).unwrap();
    let ts = Utc.with_ymd_and_hms(2025, 8, 2, 0, 0, 0).unwrap();
    assert_eq!(history.lookup("openai", "gpt-test", ts).unwrap().input, 3.0);
  }
}
