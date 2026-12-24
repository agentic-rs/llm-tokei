use crate::model::{SessionKind, UsageRecord};
use crate::pricing::{CostMode, PricingTable};
use crate::time::date_bucket;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupDim {
  Source,
  Model,
  Provider,
  Tier,
  Project,
  Date,
  Session,
}

impl GroupDim {
  pub fn parse(s: &str) -> Option<Self> {
    Some(match s.trim().to_lowercase().as_str() {
      "source" | "tool" => GroupDim::Source,
      "model" => GroupDim::Model,
      "provider" => GroupDim::Provider,
      "tier" => GroupDim::Tier,
      "project" | "cwd" => GroupDim::Project,
      "date" | "day" => GroupDim::Date,
      "session" => GroupDim::Session,
      _ => return None,
    })
  }

  pub fn label(&self) -> &'static str {
    match self {
      GroupDim::Source => "source",
      GroupDim::Model => "model",
      GroupDim::Provider => "provider",
      GroupDim::Tier => "tier",
      GroupDim::Project => "project",
      GroupDim::Date => "date",
      GroupDim::Session => "session",
    }
  }
}

#[derive(Debug, Clone, Serialize)]
pub struct Aggregate {
  pub keys: Vec<String>,
  pub input: u64,
  pub output: u64,
  pub prompt_cost: f64,
  pub completion_cost: f64,
  pub reasoning_cost: f64,
  pub cache_read_cost: f64,
  pub cache_write_cost: f64,
  pub input_bytes: u64,
  pub output_bytes: u64,
  pub input_estimated: bool,
  pub output_estimated: bool,
  pub input_bytes_estimated: bool,
  pub output_bytes_estimated: bool,
  pub reasoning: u64,
  pub cache_read: u64,
  pub cache_write: u64,
  pub total: u64,
  pub calls: u64,
  pub rounds: u64,
  pub sessions: u64,
  pub root_sessions: u64,
  pub sub_agent_sessions: u64,
  pub cost_embedded: f64,
  pub cost: f64,
  #[serde(skip)]
  pub base_cost: f64,
  #[serde(skip)]
  pub service_tier_adjusted: bool,
  pub cost_per: BTreeMap<String, f64>,
  pub first_ts: Option<DateTime<Utc>>,
  pub last_ts: Option<DateTime<Utc>>,
}

impl Aggregate {
  pub fn service_tier_multiplier(&self) -> Option<f64> {
    effective_service_tier_multiplier(self.cost, self.base_cost, self.service_tier_adjusted)
  }
}

pub(crate) fn effective_service_tier_multiplier(cost: f64, base_cost: f64, tier_adjusted: bool) -> Option<f64> {
  if !tier_adjusted || base_cost <= 0.0 {
    return None;
  }
  let multiplier = cost / base_cost;
  multiplier.is_finite().then_some(multiplier)
}

pub struct Filters {
  pub since: Option<DateTime<Utc>>,
  pub until: Option<DateTime<Utc>>,
  pub model_glob: Option<glob::Pattern>,
  pub provider_glob: Option<glob::Pattern>,
  pub cwd_glob: Option<glob::Pattern>,
}

impl Filters {
  pub fn matches(&self, r: &UsageRecord, pricing: &PricingTable) -> bool {
    if let Some(s) = self.since {
      if r.ts < s {
        return false;
      }
    }
    if let Some(u) = self.until {
      if r.ts > u {
        return false;
      }
    }
    if let Some(g) = &self.model_glob {
      let canonical = pricing.canonical_model(r.provider.as_deref(), r.model.as_deref());
      if !r.model.as_deref().is_some_and(|m| g.matches(m)) && !g.matches(&canonical) {
        return false;
      }
    }
    if let Some(g) = &self.provider_glob {
      if !r.provider.as_deref().is_some_and(|p| g.matches(p)) {
        return false;
      }
    }
    if let Some(g) = &self.cwd_glob {
      if !r.project_cwd.as_deref().is_some_and(|c| g.matches(c)) {
        return false;
      }
    }
    true
  }
}

pub fn key_for(r: &UsageRecord, dims: &[GroupDim], date_bucket_unit: &str, pricing: &PricingTable) -> Vec<String> {
  dims
    .iter()
    .map(|d| match d {
      GroupDim::Source => r.source.as_str().to_string(),
      GroupDim::Model => pricing.canonical_model(r.provider.as_deref(), r.model.as_deref()),
      GroupDim::Provider => r.provider.clone().unwrap_or_else(|| "-".into()),
      GroupDim::Tier => r.service_tier.map_or("-", |tier| tier.as_str()).into(),
      GroupDim::Project => r
        .project_name
        .clone()
        .or_else(|| {
          r.project_cwd.as_ref().map(|c| {
            std::path::Path::new(c)
              .file_name()
              .and_then(|n| n.to_str())
              .unwrap_or(c)
              .to_string()
          })
        })
        .unwrap_or_else(|| "-".into()),
      GroupDim::Date => date_bucket(r.ts, date_bucket_unit),
      GroupDim::Session => r.session_id.clone(),
    })
    .collect()
}

pub fn aggregate(
  records: &[UsageRecord],
  dims: &[GroupDim],
  date_bucket_unit: &str,
  filters: &Filters,
  pricing: &PricingTable,
  cost_per: Option<GroupDim>,
  cost_mode: CostMode,
) -> Vec<Aggregate> {
  let session_parents: BTreeMap<_, _> = records
    .iter()
    .map(|r| (r.session_id.as_str(), (r.session_kind, r.parent_session_id.as_deref())))
    .collect();
  let mut map: BTreeMap<Vec<String>, Aggregate> = BTreeMap::new();
  let mut root_session_sets: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
  let mut sub_agent_session_sets: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
  for r in records.iter().filter(|r| filters.matches(r, pricing)) {
    let key = key_for(r, dims, date_bucket_unit, pricing);
    let agg = map.entry(key.clone()).or_insert_with(|| Aggregate {
      keys: key.clone(),
      input: 0,
      output: 0,
      prompt_cost: 0.0,
      completion_cost: 0.0,
      reasoning_cost: 0.0,
      cache_read_cost: 0.0,
      cache_write_cost: 0.0,
      input_bytes: 0,
      output_bytes: 0,
      input_estimated: false,
      output_estimated: false,
      input_bytes_estimated: false,
      output_bytes_estimated: false,
      reasoning: 0,
      cache_read: 0,
      cache_write: 0,
      total: 0,
      calls: 0,
      rounds: 0,
      sessions: 0,
      root_sessions: 0,
      sub_agent_sessions: 0,
      cost_embedded: 0.0,
      cost: 0.0,
      base_cost: 0.0,
      service_tier_adjusted: false,
      cost_per: BTreeMap::new(),
      first_ts: None,
      last_ts: None,
    });
    if let Some(root) = root_session_id(&r.session_id, &session_parents) {
      root_session_sets
        .entry(key.clone())
        .or_default()
        .insert(root.to_string());
    }
    if r.session_kind == SessionKind::SubAgent {
      sub_agent_session_sets
        .entry(key)
        .or_default()
        .insert(r.session_id.clone());
    }

    agg.input += r.display_input();
    agg.output += r.display_output();
    agg.input_bytes += r.input_bytes;
    agg.output_bytes += r.output_bytes;
    agg.input_estimated |= r.input_estimated;
    agg.output_estimated |= r.output_estimated;
    agg.input_bytes_estimated |= r.input_bytes_estimated;
    agg.output_bytes_estimated |= r.output_bytes_estimated;
    agg.reasoning += r.reasoning;
    agg.cache_read += r.cache_read;
    agg.cache_write += r.cache_write;
    agg.total += r.total();
    agg.calls += r.calls;
    agg.rounds += r.rounds;
    if let Some(c) = r.cost_embedded {
      agg.cost_embedded += c;
    }
    if let Some(priced) = pricing.priced_usage(r, cost_mode) {
      let costs = priced.costs;
      agg.prompt_cost += costs.prompt;
      agg.completion_cost += costs.completion;
      agg.reasoning_cost += costs.reasoning;
      agg.cache_read_cost += costs.cache_read;
      agg.cache_write_cost += costs.cache_write;
      let cost = costs.total();
      agg.cost += cost;
      agg.base_cost += priced.base_cost;
      agg.service_tier_adjusted |= priced.service_tier_multiplier.is_some() && priced.base_cost > 0.0;
      if let Some(dim) = cost_per {
        let split_key = key_for(r, &[dim], date_bucket_unit, pricing)
          .into_iter()
          .next()
          .unwrap_or_else(|| "-".to_string());
        *agg.cost_per.entry(split_key).or_default() += cost;
      }
    }
    agg.first_ts = Some(match agg.first_ts {
      Some(t) if t < r.ts => t,
      _ => r.ts,
    });
    agg.last_ts = Some(match agg.last_ts {
      Some(t) if t > r.ts => t,
      _ => r.ts,
    });
  }
  for (key, agg) in map.iter_mut() {
    agg.root_sessions = root_session_sets.get(key).map_or(0, |set| set.len() as u64);
    agg.sub_agent_sessions = sub_agent_session_sets.get(key).map_or(0, |set| set.len() as u64);
    agg.sessions = agg.root_sessions + agg.sub_agent_sessions;
  }
  map.into_values().collect()
}

fn root_session_id<'a>(
  session_id: &'a str,
  parents: &BTreeMap<&str, (SessionKind, Option<&'a str>)>,
) -> Option<&'a str> {
  let mut current = session_id;
  let mut seen = BTreeSet::new();
  while seen.insert(current) {
    match parents.get(current) {
      Some((_, Some(parent))) => current = parent,
      // A child with no parent metadata is already counted as a subagent.
      Some((SessionKind::SubAgent, None)) => return None,
      _ => return Some(current),
    }
  }
  None
}

#[derive(Debug, Clone, Copy)]
pub enum SortKey {
  Total,
  Input,
  Output,
  Cost,
  CostBase,
  Date,
  Calls,
}

impl SortKey {
  pub fn parse(s: &str) -> Option<Self> {
    Some(match s.to_lowercase().as_str() {
      "total" => SortKey::Total,
      "input" => SortKey::Input,
      "output" => SortKey::Output,
      "cost" => SortKey::Cost,
      "cost-base" | "cost_base" | "base" => SortKey::CostBase,
      "date" | "time" => SortKey::Date,
      "calls" => SortKey::Calls,
      _ => return None,
    })
  }
}

pub fn sort_aggs(aggs: &mut [Aggregate], key: SortKey, descending: bool, unit: crate::cli::Unit) {
  aggs.sort_by(|a, b| {
    let ord = match key {
      SortKey::Total => match unit {
        crate::cli::Unit::Cost => a.cost.partial_cmp(&b.cost).unwrap_or(std::cmp::Ordering::Equal),
        _ => a.total.cmp(&b.total),
      },
      SortKey::Input => {
        if unit == crate::cli::Unit::Cost {
          shown_input_cost(a)
            .partial_cmp(&shown_input_cost(b))
            .unwrap_or(std::cmp::Ordering::Equal)
        } else if unit == crate::cli::Unit::Bytes {
          a.input_bytes.cmp(&b.input_bytes)
        } else {
          a.input.cmp(&b.input)
        }
      }
      SortKey::Output => {
        if unit == crate::cli::Unit::Cost {
          shown_output_cost(a)
            .partial_cmp(&shown_output_cost(b))
            .unwrap_or(std::cmp::Ordering::Equal)
        } else if unit == crate::cli::Unit::Bytes {
          a.output_bytes.cmp(&b.output_bytes)
        } else {
          a.output.cmp(&b.output)
        }
      }
      SortKey::Cost | SortKey::CostBase => a.cost.partial_cmp(&b.cost).unwrap_or(std::cmp::Ordering::Equal),
      SortKey::Date => a.last_ts.cmp(&b.last_ts),
      SortKey::Calls => a.calls.cmp(&b.calls),
    };
    if descending {
      ord.reverse()
    } else {
      ord
    }
  });
}

fn shown_input_cost(a: &Aggregate) -> f64 {
  a.prompt_cost + a.cache_read_cost + a.cache_write_cost
}

fn shown_output_cost(a: &Aggregate) -> f64 {
  a.completion_cost + a.reasoning_cost
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn root_session_id_follows_nested_sub_agents() {
    let parents = BTreeMap::from([
      ("root", (SessionKind::Root, None)),
      ("child", (SessionKind::SubAgent, Some("root"))),
      ("grandchild", (SessionKind::SubAgent, Some("child"))),
    ]);
    assert_eq!(root_session_id("grandchild", &parents), Some("root"));
  }

  #[test]
  fn parentless_sub_agent_is_not_also_a_root() {
    let parents = BTreeMap::from([
      ("child", (SessionKind::SubAgent, None)),
      ("grandchild", (SessionKind::SubAgent, Some("child"))),
    ]);
    assert_eq!(root_session_id("child", &parents), None);
    assert_eq!(root_session_id("grandchild", &parents), None);
  }

  #[test]
  fn root_session_id_stops_on_cycles() {
    let parents = BTreeMap::from([
      ("one", (SessionKind::SubAgent, Some("two"))),
      ("two", (SessionKind::SubAgent, Some("one"))),
    ]);
    assert_eq!(root_session_id("one", &parents), None);
  }
}
