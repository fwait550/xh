//! Shared request budget and counters for one turn. Counts only; no paths or content.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

const KNOWN_TOOLS: &[&str] = &[
    "read", "stat", "grep", "glob", "edit", "write", "shell", "skill", "subagent",
];
const NANOS_PER_MS: u128 = 1_000_000;

fn tool_key(name: &str) -> &str {
    if name.starts_with("mcp__") {
        "mcp"
    } else if KNOWN_TOOLS.contains(&name) {
        name
    } else {
        "other"
    }
}

fn sat_usize(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn now_ns(started: Instant) -> u128 {
    started.elapsed().as_nanos()
}

fn ns_to_ms(ns: u128) -> u64 {
    u64::try_from(ns / NANOS_PER_MS).unwrap_or(u64::MAX)
}

/// Stages describe complete model replies. Post-edit tools include checks
/// and further investigation, not just commands that happen to run tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Explore,
    Edit,
    PostEdit,
    Answer,
    Compact,
    InvalidArguments,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::Edit => "edit",
            Self::PostEdit => "post-edit",
            Self::Answer => "answer",
            Self::Compact => "compact",
            Self::InvalidArguments => "invalid-arguments",
        }
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhaseStats {
    pub requests: u64,
    pub model_ms: u64,
    pub input_tokens: Option<u64>,
    pub input_reports: u64,
    pub cached_tokens: Option<u64>,
    pub cache_reports: u64,
    pub output_tokens: Option<u64>,
    pub output_reports: u64,
    /// A subset of output_tokens. Never added to the billable total again.
    pub reasoning_tokens: Option<u64>,
    pub reasoning_reports: u64,
}

impl PhaseStats {
    fn record(
        &mut self,
        ms: u64,
        input: Option<u64>,
        cached: Option<u64>,
        output: Option<u64>,
        reasoning: Option<u64>,
    ) {
        self.requests = self.requests.saturating_add(1);
        self.model_ms = self.model_ms.saturating_add(ms);
        let output = output.filter(|&n| n <= i64::MAX as u64);
        let reasoning = reasoning.filter(|n| output.is_some_and(|o| *n <= o));
        for (value, sum, reports) in [
            (input, &mut self.input_tokens, &mut self.input_reports),
            (cached, &mut self.cached_tokens, &mut self.cache_reports),
            (output, &mut self.output_tokens, &mut self.output_reports),
            (
                reasoning,
                &mut self.reasoning_tokens,
                &mut self.reasoning_reports,
            ),
        ] {
            if let Some(value) = value {
                *sum = Some(sum.unwrap_or_default().saturating_add(value));
                *reports = reports.saturating_add(1);
            }
        }
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stats {
    pub max_requests: Option<u32>,
    pub requests: u64,
    pub worker_requests: u64,
    pub failed_requests: u64,
    pub request_bytes: u64,
    pub peak_request_bytes: u64,
    pub model_ms: u64,
    pub elapsed_ms: u64,
    pub tokens: Option<u64>,
    pub usage_reports: u64,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    /// Input tokens from reports containing both input and cached input.
    #[serde(default)]
    pub cache_input_tokens: Option<u64>,
    #[serde(default)]
    pub input_reports: u64,
    #[serde(default)]
    pub cache_reports: u64,
    /// Sum of previous input sizes for comparable adjacent requests.
    #[serde(default)]
    pub previous_input_tokens: u64,
    /// Cached input capped at the previous input size, per comparable pair.
    #[serde(default)]
    pub reused_input_tokens: u64,
    #[serde(default)]
    pub reuse_pairs: u64,
    /// Largest single shortfall relative to the preceding input.
    #[serde(default)]
    pub peak_reuse_gap: u64,
    pub tool_calls: u64,
    pub worker_tools: u64,
    pub failed_tools: u64,
    pub tool_ms: u64,
    #[serde(default)]
    pub first_tool_ms: Option<u64>,
    #[serde(default)]
    pub first_delegation_ms: Option<u64>,
    #[serde(default)]
    pub first_edit_ms: Option<u64>,
    pub tools: BTreeMap<String, u64>,
    pub compacted_bytes: u64,
    pub duplicate_results: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phases: BTreeMap<Phase, PhaseStats>,
}

impl Stats {
    pub fn completed_responses(&self) -> u64 {
        let invalid = self
            .phases
            .get(&Phase::InvalidArguments)
            .map_or(0, |s| s.requests);
        self.requests
            .saturating_sub(self.failed_requests.saturating_sub(invalid))
    }

    /// Missing cache details are not cache misses. Only paired input contributes.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let (cached, input) = (self.cached_tokens?, self.cache_input_tokens?);
        if self.cache_reports == 0 || input == 0 || cached > input {
            return None;
        }
        Some(cached as f64 * 100.0 / input as f64)
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let main = self.requests.saturating_sub(self.worker_requests);
        let budget = match self.max_requests {
            Some(max) => format!("{}/{}", self.requests, max),
            None => format!("{}/unlimited", self.requests),
        };
        let tokens = match self.tokens {
            Some(tokens) if self.usage_reports < self.requests => format!(
                "{tokens} (usage reported for {}/{} requests)",
                self.usage_reports, self.requests
            ),
            Some(tokens) => tokens.to_string(),
            None => "unavailable".to_owned(),
        };
        let cache = match (
            self.cache_hit_rate(),
            self.cached_tokens,
            self.cache_input_tokens,
        ) {
            (Some(rate), Some(cached), Some(input)) => {
                let reports = self.cache_reports;
                let total = self.completed_responses();
                let partial = if reports < total {
                    format!(", partial {reports}/{total} reports")
                } else {
                    String::new()
                };
                format!(
                    ", cache hit {rate:.1}% ({cached}/{input} cached input tokens, {} uncached{partial})",
                    input - cached
                )
            }
            _ => String::new(),
        };
        write!(
            f,
            "requests {} (main {}, worker {}), failed requests {}, budget {}, tools {} (worker {}, failed {}), peak request {} B, compacted {} B ({} duplicates), elapsed {} ms, model {} ms, tool {} ms, tokens {}{}",
            self.requests,
            main,
            self.worker_requests,
            self.failed_requests,
            budget,
            self.tool_calls,
            self.worker_tools,
            self.failed_tools,
            self.peak_request_bytes,
            self.compacted_bytes,
            self.duplicate_results,
            self.elapsed_ms,
            self.model_ms,
            self.tool_ms,
            tokens,
            cache,
        )?;
        if self.previous_input_tokens > 0 && self.reuse_pairs > 0 {
            let rate = 100.0 * self.reused_input_tokens as f64 / self.previous_input_tokens as f64;
            write!(
                f,
                ", previous input reuse {rate:.1}% ({} pairs, peak gap {} tokens)",
                self.reuse_pairs, self.peak_reuse_gap
            )?;
        }
        if !self.phases.is_empty() {
            f.write_str(", phases")?;
            for (phase, s) in &self.phases {
                write!(f, " {} {} req/{} ms", phase.label(), s.requests, s.model_ms)?;
                for (name, value, reports) in [
                    ("out", s.output_tokens, s.output_reports),
                    ("reasoning", s.reasoning_tokens, s.reasoning_reports),
                ] {
                    if let Some(value) = value {
                        write!(f, "/{value} {name}")?;
                        if reports < s.requests {
                            write!(f, " ({reports}/{} reports)", s.requests)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// O(1) in-flight sum: count and sum of monotonic start offsets in nanoseconds.
#[derive(Default)]
struct Active {
    count: u64,
    start_sum_ns: u128,
}

impl Active {
    fn start(&mut self, offset_ns: u128) {
        self.count = self.count.saturating_add(1);
        self.start_sum_ns = self.start_sum_ns.saturating_add(offset_ns);
    }

    fn stop(&mut self, offset_ns: u128) {
        self.count = self.count.saturating_sub(1);
        self.start_sum_ns = self.start_sum_ns.saturating_sub(offset_ns);
    }

    fn partial_ms(&self, now_ns: u128) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let total = u128::from(self.count)
            .saturating_mul(now_ns)
            .saturating_sub(self.start_sum_ns);
        ns_to_ms(total)
    }
}

#[derive(Clone)]
pub struct Meter {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    stats: Stats,
    started: Instant,
    finished: bool,
    active_requests: Active,
    active_tools: Active,
    edited: bool,
}

impl Meter {
    pub fn new(max_requests: Option<u32>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                stats: Stats {
                    max_requests,
                    ..Stats::default()
                },
                started: Instant::now(),
                finished: false,
                active_requests: Active::default(),
                active_tools: Active::default(),
                edited: false,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Live view: completed counts plus total requests, with in-flight time included.
    pub fn snapshot(&self) -> Stats {
        let inner = self.lock();
        let mut stats = inner.stats.clone();
        if inner.finished {
            return stats;
        }
        let now = now_ns(inner.started);
        stats.elapsed_ms = ns_to_ms(now);
        stats.model_ms = stats
            .model_ms
            .saturating_add(inner.active_requests.partial_ms(now));
        stats.tool_ms = stats
            .tool_ms
            .saturating_add(inner.active_tools.partial_ms(now));
        stats
    }

    /// Terminal view: in-flight requests and tools become cancelled failures.
    /// Late guard exits after finalization are ignored, so repeated calls are stable.
    pub fn final_stats(&self) -> Stats {
        let mut inner = self.lock();
        if inner.finished {
            return inner.stats.clone();
        }
        inner.finished = true;
        let now = now_ns(inner.started);
        let active_requests = std::mem::take(&mut inner.active_requests);
        let active_tools = std::mem::take(&mut inner.active_tools);
        let stats = &mut inner.stats;
        stats.model_ms = stats
            .model_ms
            .saturating_add(active_requests.partial_ms(now));
        stats.tool_ms = stats.tool_ms.saturating_add(active_tools.partial_ms(now));
        stats.failed_requests = stats.failed_requests.saturating_add(active_requests.count);
        stats.failed_tools = stats.failed_tools.saturating_add(active_tools.count);
        stats.elapsed_ms = ns_to_ms(now);
        stats.clone()
    }

    pub fn remaining(&self) -> Option<u32> {
        let inner = self.lock();
        inner.stats.max_requests.map(|max| {
            let used = u32::try_from(inner.stats.requests).unwrap_or(u32::MAX);
            max.saturating_sub(used)
        })
    }

    pub fn request(&self, worker: bool, encoded_bytes: usize) -> Result<RequestGuard, String> {
        let mut inner = self.lock();
        if inner.finished {
            return Err("Turn already ended".into());
        }
        if let Some(max) = inner.stats.max_requests
            && inner.stats.requests >= u64::from(max)
        {
            return Err(format!(
                "Model request budget exhausted: limit {max} requests"
            ));
        }
        let offset_ns = now_ns(inner.started);
        let stats = &mut inner.stats;
        stats.requests = stats.requests.saturating_add(1);
        if worker {
            stats.worker_requests = stats.worker_requests.saturating_add(1);
        }
        let bytes = sat_usize(encoded_bytes);
        stats.request_bytes = stats.request_bytes.saturating_add(bytes);
        stats.peak_request_bytes = stats.peak_request_bytes.max(bytes);
        inner.active_requests.start(offset_ns);
        Ok(RequestGuard {
            meter: self.clone(),
            offset_ns,
            // A worker may edit while another request is in flight. Use the
            // state at admission rather than when a response arrives.
            after_edit: inner.edited,
            done: false,
        })
    }

    pub fn delegated(&self) {
        let mut inner = self.lock();
        if !inner.finished {
            let offset = ns_to_ms(now_ns(inner.started));
            inner.stats.first_delegation_ms.get_or_insert(offset);
        }
    }

    pub fn tool(&self, worker: bool, name: &str) -> Result<ToolGuard, String> {
        let mut inner = self.lock();
        if inner.finished {
            return Err("Turn already ended".into());
        }
        let offset_ns = now_ns(inner.started);
        let stats = &mut inner.stats;
        stats.tool_calls = stats.tool_calls.saturating_add(1);
        if worker {
            stats.worker_tools = stats.worker_tools.saturating_add(1);
        }
        let offset_ms = ns_to_ms(offset_ns);
        stats.first_tool_ms.get_or_insert(offset_ms);
        if matches!(name, "edit" | "write") {
            stats.first_edit_ms.get_or_insert(offset_ms);
        }
        let count = stats.tools.entry(tool_key(name).to_owned()).or_default();
        *count = count.saturating_add(1);
        inner.active_tools.start(offset_ns);
        Ok(ToolGuard {
            meter: self.clone(),
            offset_ns,
            editing: matches!(name, "edit" | "write"),
            done: false,
        })
    }

    pub fn cache_reuse(&self, previous: u64, cached: u64) {
        let mut inner = self.lock();
        if inner.finished || previous == 0 {
            return;
        }
        let stats = &mut inner.stats;
        stats.previous_input_tokens = stats.previous_input_tokens.saturating_add(previous);
        stats.reused_input_tokens = stats
            .reused_input_tokens
            .saturating_add(cached.min(previous));
        stats.reuse_pairs = stats.reuse_pairs.saturating_add(1);
        stats.peak_reuse_gap = stats.peak_reuse_gap.max(previous.saturating_sub(cached));
    }

    pub fn compact(&self, saved: usize, duplicates: usize) {
        let mut inner = self.lock();
        if inner.finished {
            return;
        }
        let stats = &mut inner.stats;
        stats.compacted_bytes = stats.compacted_bytes.saturating_add(sat_usize(saved));
        stats.duplicate_results = stats
            .duplicate_results
            .saturating_add(sat_usize(duplicates));
    }
}

pub struct RequestGuard {
    meter: Meter,
    offset_ns: u128,
    after_edit: bool,
    done: bool,
}

impl RequestGuard {
    fn settle(
        &mut self,
        tokens: Option<u64>,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        details: Option<(Phase, Option<u64>, Option<u64>)>,
        failed: bool,
    ) {
        self.done = true;
        let mut inner = self.meter.lock();
        if inner.finished {
            return;
        }
        let now = now_ns(inner.started);
        inner.active_requests.stop(self.offset_ns);
        let stats = &mut inner.stats;
        let ms = ns_to_ms(now.saturating_sub(self.offset_ns));
        stats.model_ms = stats.model_ms.saturating_add(ms);
        if failed || matches!(details, Some((Phase::InvalidArguments, ..))) {
            stats.failed_requests = stats.failed_requests.saturating_add(1);
        }
        if failed {
            return;
        }
        if let Some(tokens) = tokens {
            stats.tokens = Some(stats.tokens.unwrap_or(0).saturating_add(tokens));
            stats.usage_reports = stats.usage_reports.saturating_add(1);
        }
        let input = input_tokens.filter(|&n| n <= i64::MAX as u64);
        let cached = cached_tokens.filter(|&n| input.is_some_and(|i| n <= i));
        if let Some((phase, output, reasoning)) = details {
            let phase = match phase {
                Phase::Explore if self.after_edit => Phase::PostEdit,
                phase => phase,
            };
            stats
                .phases
                .entry(phase)
                .or_default()
                .record(ms, input, cached, output, reasoning);
        }
        if let Some(input) = input {
            stats.input_tokens = Some(stats.input_tokens.unwrap_or(0).saturating_add(input));
            stats.input_reports = stats.input_reports.saturating_add(1);
            if let Some(cached) = cached {
                stats.cached_tokens = Some(stats.cached_tokens.unwrap_or(0).saturating_add(cached));
                stats.cache_input_tokens =
                    Some(stats.cache_input_tokens.unwrap_or(0).saturating_add(input));
                stats.cache_reports = stats.cache_reports.saturating_add(1);
            }
        }
    }

    pub fn finish(mut self, tokens: Option<u64>) {
        self.settle(tokens, None, None, None, false);
    }

    pub fn finish_usage(
        mut self,
        tokens: Option<u64>,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
    ) {
        self.settle(tokens, input_tokens, cached_tokens, None, false);
    }

    pub fn finish_phase(
        mut self,
        phase: Phase,
        tokens: Option<u64>,
        input: Option<u64>,
        cached: Option<u64>,
        output: Option<u64>,
        reasoning: Option<u64>,
    ) {
        self.settle(
            tokens,
            input,
            cached,
            Some((phase, output, reasoning)),
            false,
        );
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if !self.done {
            self.settle(None, None, None, None, true);
        }
    }
}

pub struct ToolGuard {
    meter: Meter,
    offset_ns: u128,
    editing: bool,
    done: bool,
}

impl ToolGuard {
    fn settle(&mut self, success: bool) {
        self.done = true;
        let mut inner = self.meter.lock();
        if inner.finished {
            return;
        }
        let now = now_ns(inner.started);
        inner.active_tools.stop(self.offset_ns);
        inner.edited |= self.editing && success;
        let stats = &mut inner.stats;
        stats.tool_ms = stats
            .tool_ms
            .saturating_add(ns_to_ms(now.saturating_sub(self.offset_ns)));
        if !success {
            stats.failed_tools = stats.failed_tools.saturating_add(1);
        }
    }

    pub fn finish(mut self, success: bool) {
        self.settle(success);
    }
}

impl Drop for ToolGuard {
    fn drop(&mut self) {
        if !self.done {
            self.settle(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn budget_requests_and_usage() {
        let meter = Meter::new(Some(2));
        assert_eq!(meter.remaining(), Some(2));
        meter.request(false, 100).unwrap().finish(Some(50));
        let second = meter.request(true, 250).unwrap();
        assert_eq!(meter.remaining(), Some(0));

        let err = meter.request(false, 300).err().unwrap();
        assert!(err.contains("Model request budget exhausted"));
        assert!(err.contains('2'));

        let stats = meter.snapshot();
        assert_eq!(stats.requests, 2);
        assert_eq!(stats.worker_requests, 1);
        assert_eq!(stats.failed_requests, 0);
        assert_eq!(stats.request_bytes, 350);
        assert_eq!(stats.peak_request_bytes, 250);
        assert_eq!(stats.tokens, Some(50));
        assert_eq!(stats.usage_reports, 1);

        second.finish(None);
        let stats = meter.snapshot();
        assert_eq!(stats.tokens, Some(50));
        assert_eq!(stats.usage_reports, 1);

        let zero = Meter::new(Some(0));
        assert_eq!(zero.remaining(), Some(0));
        assert!(zero.request(false, 1).err().unwrap().contains('0'));

        let unlimited = Meter::new(None);
        assert_eq!(unlimited.remaining(), None);
        unlimited.request(false, 10).unwrap().finish(None);
        assert_eq!(unlimited.snapshot().requests, 1);
    }

    #[test]
    fn concurrent_requests_respect_budget() {
        const THREADS: usize = 8;
        const ATTEMPTS: usize = 40;
        const BUDGET: u32 = 17;
        let meter = Meter::new(Some(BUDGET));
        let barrier = Barrier::new(THREADS);
        let accepted: usize = thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|id| {
                    let meter = meter.clone();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let mut accepted = 0;
                        for attempt in 0..ATTEMPTS {
                            match meter.request(id % 2 == 0, attempt) {
                                Ok(guard) => {
                                    accepted += 1;
                                    guard.finish(Some(1));
                                }
                                Err(err) => {
                                    assert!(err.contains("Model request budget exhausted"))
                                }
                            }
                        }
                        accepted
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(accepted, BUDGET as usize);
        let stats = meter.snapshot();
        assert_eq!(stats.requests, u64::from(BUDGET));
        assert_eq!(meter.remaining(), Some(0));
        assert_eq!(stats.usage_reports, u64::from(BUDGET));
        assert_eq!(stats.tokens, Some(u64::from(BUDGET)));
        assert_eq!(stats.failed_requests, 0);
        assert!(stats.request_bytes > 0);
        assert!(stats.worker_requests <= stats.requests);
    }

    #[test]
    fn snapshot_includes_inflight_and_final_stats_cancels_them() {
        let meter = Meter::new(None);
        meter.request(false, 10).unwrap().finish(Some(7));
        let request = meter.request(true, 20).unwrap();
        let tool = meter.tool(true, "read").unwrap();
        thread::sleep(Duration::from_millis(2));

        let live = meter.snapshot();
        assert_eq!(live.requests, 2);
        assert_eq!(live.worker_requests, 1);
        assert_eq!(live.failed_requests, 0);
        assert_eq!(live.tool_calls, 1);
        assert_eq!(live.failed_tools, 0);
        assert_eq!(live.tokens, Some(7));
        assert_eq!(live.usage_reports, 1);
        assert!(live.model_ms >= 1);
        assert!(live.tool_ms >= 1);

        let final_stats = meter.final_stats();
        assert_eq!(final_stats.requests, 2);
        assert_eq!(final_stats.failed_requests, 1);
        assert_eq!(final_stats.failed_tools, 1);
        assert!(final_stats.model_ms >= live.model_ms);
        assert!(final_stats.tool_ms >= live.tool_ms);

        // Guards exiting after finalization must not change terminal counts.
        request.finish(Some(100));
        tool.finish(true);
        assert!(meter.request(false, 1).is_err());
        assert!(meter.tool(true, "edit").is_err());
        meter.delegated();
        meter.compact(100, 1);
        thread::sleep(Duration::from_millis(2));
        assert_eq!(meter.snapshot(), final_stats);
        assert_eq!(meter.final_stats(), final_stats);
    }

    #[test]
    fn request_drop_counts_failure_once() {
        let meter = Meter::new(None);
        meter.request(false, 5).unwrap().finish(Some(3));
        drop(meter.request(true, 5).unwrap());
        let guard = meter.request(false, 5).unwrap();
        thread::sleep(Duration::from_millis(2));
        guard.finish(None);
        let stats = meter.snapshot();
        assert_eq!(stats.requests, 3);
        assert_eq!(stats.failed_requests, 1);
        assert_eq!(stats.usage_reports, 1);
        assert_eq!(stats.tokens, Some(3));
        assert!(stats.model_ms >= 1);
        assert!(stats.elapsed_ms >= stats.model_ms);
    }

    #[test]
    fn counters_saturate() {
        let meter = Meter::new(None);
        {
            let mut inner = meter.lock();
            inner.stats.model_ms = u64::MAX;
            inner.stats.failed_requests = u64::MAX;
            inner.stats.request_bytes = u64::MAX;
            inner.stats.tokens = Some(u64::MAX - 2);
            inner.stats.usage_reports = u64::MAX;
            inner.stats.tool_ms = u64::MAX;
            inner.stats.failed_tools = u64::MAX;
            inner.stats.compacted_bytes = u64::MAX - 3;
            inner.stats.duplicate_results = u64::MAX;
        }
        meter.request(false, 1).unwrap().finish(Some(10));
        let guard = meter.request(false, usize::MAX).unwrap();
        assert_eq!(meter.snapshot().model_ms, u64::MAX);
        let tool = meter.tool(false, "read").unwrap();
        assert_eq!(meter.snapshot().tool_ms, u64::MAX);
        meter.compact(usize::MAX, usize::MAX);
        let stats = meter.final_stats();
        assert_eq!(stats.model_ms, u64::MAX);
        drop(guard);
        drop(tool);
        assert_eq!(stats.request_bytes, u64::MAX);
        assert_eq!(stats.tokens, Some(u64::MAX));
        assert_eq!(stats.usage_reports, u64::MAX);
        assert_eq!(stats.failed_requests, u64::MAX);
        assert_eq!(stats.tool_ms, u64::MAX);
        assert_eq!(stats.failed_tools, u64::MAX);
        assert_eq!(stats.compacted_bytes, u64::MAX);
        assert_eq!(stats.duplicate_results, u64::MAX);
    }

    #[test]
    fn tools_are_bucketed_and_counted() {
        let meter = Meter::new(None);
        meter.tool(false, "read").unwrap().finish(true);
        meter.tool(false, "shell").unwrap().finish(false);
        meter
            .tool(true, "mcp__server__search")
            .unwrap()
            .finish(true);
        meter.tool(true, "mcp__other").unwrap().finish(true);
        meter.tool(false, "forged_name").unwrap().finish(true);
        meter.tool(true, "read").unwrap().finish(true);
        drop(meter.tool(true, "edit").unwrap());
        meter.tool(true, "write").unwrap().finish(true);
        meter.tool(true, "move").unwrap().finish(true);
        meter.tool(true, "delete").unwrap().finish(true);
        let stats = meter.snapshot();
        assert_eq!(stats.tool_calls, 10);
        assert_eq!(stats.worker_tools, 7);
        assert_eq!(stats.failed_tools, 2);
        assert_eq!(stats.tools.get("read"), Some(&2));
        assert_eq!(stats.tools.get("shell"), Some(&1));
        assert_eq!(stats.tools.get("mcp"), Some(&2));
        assert_eq!(stats.tools.get("other"), Some(&3));
        assert_eq!(stats.tools.get("edit"), Some(&1));
        assert_eq!(stats.tools.get("write"), Some(&1));
        assert_eq!(stats.tools.len(), 6);
        assert!(!stats.tools.contains_key("forged_name"));
        assert!(!stats.tools.contains_key("move") && !stats.tools.contains_key("delete"));
    }

    #[test]
    fn concurrent_tools_are_counted() {
        const THREADS: usize = 8;
        const CALLS: usize = 48;
        let meter = Meter::new(None);
        let barrier = Barrier::new(THREADS);
        thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|id| {
                    let meter = meter.clone();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        for call in 0..CALLS {
                            let name = match call % 4 {
                                0 => "read",
                                1 => "mcp__demo__run",
                                2 => "forged",
                                _ => "shell",
                            };
                            let guard = meter.tool(id % 2 == 0, name).unwrap();
                            match call % 3 {
                                0 => guard.finish(true),
                                1 => guard.finish(false),
                                _ => drop(guard),
                            }
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        });
        let stats = meter.snapshot();
        let total = (THREADS * CALLS) as u64;
        assert_eq!(stats.tool_calls, total);
        assert_eq!(stats.worker_tools, total / 2);
        assert_eq!(stats.tools.values().sum::<u64>(), total);
        assert_eq!(stats.tools.get("read"), Some(&(total / 4)));
        assert_eq!(stats.tools.get("mcp"), Some(&(total / 4)));
        assert_eq!(stats.tools.get("other"), Some(&(total / 4)));
        assert_eq!(stats.tools.get("shell"), Some(&(total / 4)));
        assert!(!stats.tools.contains_key("forged"));
        let failures_per_group = (CALLS * 2 / 3) as u64;
        assert_eq!(stats.failed_tools, failures_per_group * THREADS as u64);
    }

    #[test]
    fn compaction_json_and_display() {
        let meter = Meter::new(Some(10));
        meter.request(false, 120).unwrap().finish(Some(40));
        meter.request(true, 300).unwrap().finish(None);
        drop(meter.request(false, 80).unwrap());
        meter.tool(false, "read").unwrap().finish(true);
        drop(meter.tool(true, "shell").unwrap());
        meter.compact(64, 1);
        meter.compact(36, 2);
        let stats = meter.snapshot();
        assert_eq!(stats.compacted_bytes, 100);
        assert_eq!(stats.duplicate_results, 3);

        let line = stats.to_string();
        assert!(!line.contains('\n'));
        assert!(line.contains("requests 3 (main 2, worker 1)"));
        assert!(line.contains("failed requests 1"));
        assert!(line.contains("budget 3/10"));
        assert!(line.contains("tools 2 (worker 1, failed 1)"));
        assert!(line.contains("peak request 300 B"));
        assert!(line.contains("compacted 100 B (3 duplicates)"));
        assert!(line.contains("elapsed "));
        assert!(line.contains("tokens 40 (usage reported for 1/3 requests)"));

        let missing = Meter::new(None).snapshot().to_string();
        assert!(missing.contains("budget 0/unlimited"));
        assert!(missing.contains("tokens unavailable"));

        let full = Stats {
            max_requests: None,
            requests: 1,
            usage_reports: 1,
            tokens: Some(9),
            ..Stats::default()
        };
        assert!(full.to_string().ends_with("tokens 9"));

        let json = serde_json::to_string(&stats).unwrap();
        let restored: Stats = serde_json::from_str(&json).unwrap();
        assert_eq!(stats, restored);
    }

    #[test]
    fn phases_track_successful_replies_and_changes_at_admission() {
        let meter = Meter::new(None);
        let slow = meter.request(false, 30).unwrap();
        meter.tool(false, "edit").unwrap().finish(false);
        meter.request(false, 20).unwrap().finish_phase(
            Phase::Explore,
            None,
            None,
            None,
            None,
            None,
        );
        meter.tool(true, "write").unwrap().finish(true);
        slow.finish_phase(
            Phase::Explore,
            Some(120),
            Some(100),
            Some(80),
            Some(20),
            Some(5),
        );
        meter.request(true, 10).unwrap().finish_phase(
            Phase::Explore,
            Some(25),
            Some(20),
            Some(21),
            Some(5),
            Some(6),
        );
        drop(meter.request(false, 2).unwrap());
        let stats = meter.final_stats();
        let explore = &stats.phases[&Phase::Explore];
        assert_eq!(explore.requests, 2);
        assert_eq!(explore.reasoning_reports, 1);
        assert_eq!(explore.reasoning_tokens, Some(5));
        assert_eq!(explore.cached_tokens, Some(80));
        let post = &stats.phases[&Phase::PostEdit];
        assert_eq!(post.requests, 1);
        assert_eq!(post.cached_tokens, None);
        assert_eq!(post.reasoning_tokens, None);
        assert_eq!(post.output_tokens, Some(5));
        assert_eq!(stats.tokens, Some(145));
        assert_eq!(stats.failed_requests, 1);
        assert!(stats.to_string().contains("5 reasoning (1/2 reports)"));
        let mut legacy = serde_json::to_value(&stats).unwrap();
        legacy.as_object_mut().unwrap().remove("phases");
        let restored: Stats = serde_json::from_value(legacy).unwrap();
        assert!(restored.phases.is_empty());
        assert!(!restored.to_string().contains("phases"));
    }

    #[test]
    fn cache_usage_counts_only_valid_pairs_and_handles_partial_reports() {
        let meter = Meter::new(None);
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(120), Some(100), Some(40));
        meter
            .request(true, 1)
            .unwrap()
            .finish_usage(Some(60), Some(50), None);
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(None, Some(30), Some(10));
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(10), Some(10), Some(11));
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(10), Some(u64::MAX), Some(u64::MAX));
        drop(meter.request(false, 1).unwrap());
        let stats = meter.snapshot();
        assert_eq!(stats.requests, 6);
        assert_eq!(stats.failed_requests, 1);
        assert_eq!(stats.tokens, Some(200));
        assert_eq!(stats.usage_reports, 4);
        assert_eq!(stats.input_tokens, Some(190));
        assert_eq!(stats.input_reports, 4);
        assert_eq!(stats.cached_tokens, Some(50));
        assert_eq!(stats.cache_input_tokens, Some(130));
        assert_eq!(stats.cache_reports, 2);
        let line = stats.to_string();
        assert!(line.contains(
            "cache hit 38.5% (50/130 cached input tokens, 80 uncached, partial 2/5 reports)"
        ));
    }

    #[test]
    fn display_cache_hit_rate_is_weighted_by_paired_input() {
        let meter = Meter::new(None);
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(120), Some(100), Some(40));
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(100), Some(100), Some(10));
        meter
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(50), Some(900), None);
        let line = meter.snapshot().to_string();
        assert!(line.contains(
            "cache hit 25.0% (50/200 cached input tokens, 150 uncached, partial 2/3 reports)"
        ));

        let zero = Meter::new(None);
        zero.request(false, 1)
            .unwrap()
            .finish_usage(Some(10), Some(10), Some(0));
        let line = zero.snapshot().to_string();
        assert!(line.contains("cache hit 0.0% (0/10 cached input tokens, 10 uncached)"));
        assert!(!line.contains("partial"));

        let zero_input = Meter::new(None);
        zero_input
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(10), Some(0), Some(0));
        let stats = zero_input.snapshot();
        assert_eq!(stats.cache_reports, 1);
        assert_eq!(stats.cache_hit_rate(), None);
        assert!(!stats.to_string().contains("cache hit"));

        let input_only = Meter::new(None);
        input_only
            .request(false, 1)
            .unwrap()
            .finish_usage(Some(10), Some(10), None);
        assert!(!input_only.snapshot().to_string().contains("cache hit"));

        let failed = Meter::new(None);
        drop(failed.request(false, 1).unwrap());
        let stats = failed.snapshot();
        assert_eq!(stats.input_tokens, None);
        assert_eq!(stats.cached_tokens, None);
        assert_eq!(stats.cache_input_tokens, None);
        assert_eq!(stats.input_reports, 0);
        assert_eq!(stats.cache_reports, 0);
    }

    #[test]
    fn stats_cache_fields_default_for_legacy_json() {
        let mut value = serde_json::to_value(Stats::default()).unwrap();
        let fields = value.as_object_mut().unwrap();
        for key in [
            "input_tokens",
            "cached_tokens",
            "cache_input_tokens",
            "input_reports",
            "cache_reports",
        ] {
            assert!(fields.remove(key).is_some());
        }
        let restored: Stats = serde_json::from_value(value).unwrap();
        assert_eq!(restored.input_tokens, None);
        assert_eq!(restored.cached_tokens, None);
        assert_eq!(restored.cache_input_tokens, None);
        assert_eq!(restored.input_reports, 0);
        assert_eq!(restored.cache_reports, 0);
    }

    #[test]
    fn first_activity_timestamps() {
        let meter = Meter::new(None);
        let empty = meter.snapshot();
        assert_eq!(empty.first_tool_ms, None);
        assert_eq!(empty.first_delegation_ms, None);
        assert_eq!(empty.first_edit_ms, None);

        thread::sleep(Duration::from_millis(2));
        meter.tool(false, "read").unwrap().finish(true);
        thread::sleep(Duration::from_millis(2));
        meter.tool(false, "write").unwrap().finish(true);
        thread::sleep(Duration::from_millis(2));
        meter.tool(true, "subagent").unwrap().finish(true);
        assert!(meter.snapshot().first_delegation_ms.is_none());
        meter.delegated();

        let stats = meter.snapshot();
        let first_tool = stats.first_tool_ms.unwrap();
        let first_edit = stats.first_edit_ms.unwrap();
        let first_delegation = stats.first_delegation_ms.unwrap();
        assert!(first_tool >= 1);
        assert!(first_edit >= first_tool);
        assert!(first_delegation >= first_edit);

        for tool in ["edit", "write", "subagent"] {
            meter.tool(true, tool).unwrap().finish(true);
        }
        meter.delegated();
        let later = meter.snapshot();
        assert_eq!(later.first_tool_ms, Some(first_tool));
        assert_eq!(later.first_edit_ms, Some(first_edit));
        assert_eq!(later.first_delegation_ms, Some(first_delegation));

        let mut json = serde_json::to_value(&stats).unwrap();
        let fields = json.as_object_mut().unwrap();
        for key in ["first_tool_ms", "first_delegation_ms", "first_edit_ms"] {
            assert!(fields.remove(key).is_some());
        }
        let restored: Stats = serde_json::from_value(json).unwrap();
        assert_eq!(restored.first_tool_ms, None);
        assert_eq!(restored.first_delegation_ms, None);
        assert_eq!(restored.first_edit_ms, None);
    }
}
