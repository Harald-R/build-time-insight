//! Reconstructs compile-time events and aggregates per-unit results.

use std::cmp::min;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use itertools::Itertools;
use rayon::iter::{
    IntoParallelIterator, IntoParallelRefIterator, IntoParallelRefMutIterator, ParallelIterator,
};
use serde::{Deserialize, Serialize};

use crate::build_traces::{FileTrace, LoopControl, TraceNode, TraceTree};
use crate::interner::{Interner, StringId};
use crate::raw_trace::*;

fn build_pool(jobs: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(jobs)
        .build()
        .expect("failed to build rayon thread pool")
}

// Pool used by the default (test-facing) `analyze` entry point
static POOL: LazyLock<rayon::ThreadPool> =
    LazyLock::new(|| build_pool(std::thread::available_parallelism().map_or(1, |n| n.get())));

/// Stores the analysis result for one translation unit.
#[derive(Debug, Serialize, Deserialize)]
pub struct UnitAnalysis {
    /// Total duration of the compilation.
    pub total_duration: i64,
    /// Duration of the frontend phase.
    pub frontend_duration: i64,
    /// Duration of the backend phase.
    pub backend_duration: i64,
    /// Total duration of template instantiation.
    pub template_instantiation_duration: i64,
    /// Duration of header parsing per header.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub header_parse_duration: HashMap<StringId, i64>,
    /// Inclusion chain counts per header.
    /// The chain is stored as the prefix of includers only (the header itself is
    /// the map key); the header's own name is not repeated in its chain.
    pub header_inclusion_paths: BTreeMap<StringId, BTreeMap<Vec<StringId>, i64>>,
    /// Usage type of each header directly included by this unit.
    ///
    /// Transitively included headers are not classified: their `#include` is
    /// not in this translation unit, so "unused" would not be actionable here.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub header_usage: HashMap<StringId, crate::header_usage::HeaderUsage>,
    /// Duration and count per function template instantiation.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub function_template_instantiations: HashMap<StringId, TemplateInstantiation>,
    /// Duration and count per class template instantiation.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub class_template_instantiations: HashMap<StringId, TemplateInstantiation>,
}

/// Stores the duration and count for one template instantiation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateInstantiation {
    /// Total duration of the instantiations.
    pub total_duration: i64,
    /// Number of instantiations.
    pub num_instantiations: i64,
}

impl TemplateInstantiation {
    /// Creates a template instantiation with the given duration.
    pub fn new(duration: i64) -> Self {
        Self {
            total_duration: duration,
            num_instantiations: 1,
        }
    }

    /// Adds one instantiation with the given duration.
    pub fn add(&mut self, duration: i64) {
        self.total_duration += duration;
        self.num_instantiations += 1;
    }

    /// Merges the values of another instantiation into this one.
    pub fn merge(&mut self, other: &Self) {
        self.total_duration += other.total_duration;
        self.num_instantiations += other.num_instantiations;
    }

    /// Average duration per instantiation, in microseconds.
    pub fn avg_duration(&self) -> i64 {
        if self.num_instantiations == 0 {
            0
        } else {
            self.total_duration / self.num_instantiations
        }
    }
}

impl UnitAnalysis {
    /// Returns the function template instantiation with the largest duration.
    pub fn largest_function_template_instantiation(
        &self,
    ) -> Option<(&StringId, &TemplateInstantiation)> {
        self.function_template_instantiations
            .iter()
            .max_by(|a, b| a.1.total_duration.cmp(&b.1.total_duration))
    }

    /// Returns the class template instantiation with the largest duration.
    pub fn largest_class_template_instantiation(
        &self,
    ) -> Option<(&StringId, &TemplateInstantiation)> {
        self.class_template_instantiations
            .iter()
            .max_by(|a, b| a.1.total_duration.cmp(&b.1.total_duration))
    }

    /// Merges another analysis of the same translation unit into this one.
    /// Clang <= 21 splits module interfaces into a PCM-producing frontend job
    /// and a PCM-to-object backend job, each with its own trace.
    fn merge(&mut self, other: Self) {
        self.total_duration += other.total_duration;
        self.frontend_duration += other.frontend_duration;
        self.backend_duration += other.backend_duration;
        self.template_instantiation_duration += other.template_instantiation_duration;

        for (header, duration) in other.header_parse_duration {
            *self.header_parse_duration.entry(header).or_default() += duration;
        }
        for (header, chains) in other.header_inclusion_paths {
            let target = self.header_inclusion_paths.entry(header).or_default();
            for (chain, count) in chains {
                *target.entry(chain).or_default() += count;
            }
        }
        for (header, usage) in other.header_usage {
            self.header_usage.entry(header).or_insert(usage);
        }
        for (name, inst) in other.function_template_instantiations {
            self.function_template_instantiations
                .entry(name)
                .and_modify(|existing| existing.merge(&inst))
                .or_insert(inst);
        }
        for (name, inst) in other.class_template_instantiations {
            self.class_template_instantiations
                .entry(name)
                .and_modify(|existing| existing.merge(&inst))
                .or_insert(inst);
        }
    }
}

/// Stores the analysis result for one header.
#[derive(Debug, Serialize, Deserialize)]
pub struct HeaderAnalysis {
    /// Total duration of header parsing.
    pub parse_duration: i64,
    /// Number of times the header was included.
    pub num_inclusions: i64,
    /// Units that directly included the header but used nothing from it.
    pub unused_units: usize,
    /// Units that directly included the header and only needed declarations.
    pub forward_declarable_units: usize,
    /// Units that directly included the header and required its definitions.
    pub definition_required_units: usize,
    /// Number of inclusions per inclusion chain.
    pub inclusion_paths: BTreeMap<Vec<StringId>, i64>,
}

impl HeaderAnalysis {
    /// Average parse time per inclusion, in microseconds
    pub fn avg_inclusion_time(&self) -> i64 {
        if self.num_inclusions == 0 {
            0
        } else {
            self.parse_duration / self.num_inclusions
        }
    }
}

/// Stores the analysis results for one build.
#[derive(Debug, Serialize, Deserialize)]
pub struct AnalysisResult {
    /// Analysis results per translation unit.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub unit_analysis: HashMap<StringId, UnitAnalysis>,
    /// Analysis results per header.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub header_analysis: HashMap<StringId, HeaderAnalysis>,
    /// Duration and count per function template instantiation.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub function_template_instantiations: HashMap<StringId, TemplateInstantiation>,
    /// Duration and count per class template instantiation.
    #[serde(serialize_with = "crate::report::serialize_sorted_map")]
    pub class_template_instantiations: HashMap<StringId, TemplateInstantiation>,
    /// CMake target dependency graph, when target data is available.
    #[serde(default)]
    pub targets: Option<crate::targets::TargetGraph>,
}

impl AnalysisResult {
    /// Builds a complete analysis result from per-unit results.
    pub fn from(unit_analysis: HashMap<StringId, UnitAnalysis>) -> Self {
        let header_analysis = Self::get_per_header_analysis(&unit_analysis);
        let (function_template_instantiations, class_template_instantiations) =
            Self::get_per_build_template_instantiations(&unit_analysis);
        AnalysisResult {
            unit_analysis,
            header_analysis,
            function_template_instantiations,
            class_template_instantiations,
            targets: None,
        }
    }

    fn get_per_build_template_instantiations(
        per_unit_analysis: &HashMap<StringId, UnitAnalysis>,
    ) -> (
        HashMap<StringId, TemplateInstantiation>,
        HashMap<StringId, TemplateInstantiation>,
    ) {
        let mut function_template_instantiations: HashMap<StringId, TemplateInstantiation> =
            HashMap::new();
        let mut class_template_instantiations: HashMap<StringId, TemplateInstantiation> =
            HashMap::new();
        for analysis in per_unit_analysis.values() {
            for (name, inst) in &analysis.function_template_instantiations {
                function_template_instantiations
                    .entry(*name)
                    .and_modify(|val| val.merge(inst))
                    .or_insert_with(|| inst.clone());
            }
            for (name, inst) in &analysis.class_template_instantiations {
                class_template_instantiations
                    .entry(*name)
                    .and_modify(|val| val.merge(inst))
                    .or_insert_with(|| inst.clone());
            }
        }
        (
            function_template_instantiations,
            class_template_instantiations,
        )
    }

    /// Returns the template instantiations with the largest durations.
    pub fn longest_template_instantiations(
        &self,
        num_items: usize,
    ) -> impl Iterator<Item = (&str, &StringId, &TemplateInstantiation)> {
        let num_items = min(
            self.function_template_instantiations.len() + self.class_template_instantiations.len(),
            num_items,
        );
        self.function_template_instantiations
            .iter()
            .map(|(name, inst)| ("function", name, inst))
            .chain(
                self.class_template_instantiations
                    .iter()
                    .map(|(name, inst)| ("class", name, inst)),
            )
            .k_largest_by(num_items, |a, b| {
                a.2.total_duration.cmp(&b.2.total_duration)
            })
    }

    fn get_per_header_analysis(
        per_unit_analysis: &HashMap<StringId, UnitAnalysis>,
    ) -> HashMap<StringId, HeaderAnalysis> {
        let mut header_analysis: HashMap<StringId, HeaderAnalysis> = HashMap::new();
        for analysis in per_unit_analysis.values() {
            // `header_parse_duration` has one entry per unit, but a header can be
            // entered several times by the same unit (e.g. <bits/mathcalls.h> is
            // pulled in repeatedly by <math.h>). `header_inclusion_paths` has one
            // entry per `Source` span, so summing its counts gives the number of
            // inclusions rather than the number of units. This runs before
            // `Report::slim` prunes the chains, so the counts are still complete.
            // Without chain data (the ParseDeclaration fallback), assume the unit
            // included the header once.
            let mut headers: Vec<StringId> =
                analysis.header_parse_duration.keys().copied().collect();
            headers.extend(analysis.header_inclusion_paths.keys().copied());
            headers.sort_unstable();
            headers.dedup();

            for header in headers {
                let duration = analysis
                    .header_parse_duration
                    .get(&header)
                    .copied()
                    .unwrap_or(0);
                let num_inclusions = analysis
                    .header_inclusion_paths
                    .get(&header)
                    .map(|chains| chains.values().copied().sum::<i64>())
                    .filter(|&count| count > 0)
                    .unwrap_or(1);
                header_analysis
                    .entry(header)
                    .and_modify(|val| {
                        val.parse_duration += duration;
                        val.num_inclusions += num_inclusions;
                    })
                    .or_insert(HeaderAnalysis {
                        parse_duration: duration,
                        num_inclusions,
                        unused_units: 0,
                        forward_declarable_units: 0,
                        definition_required_units: 0,
                        inclusion_paths: BTreeMap::new(),
                    });
            }
        }
        for analysis in per_unit_analysis.values() {
            for (header, usage) in &analysis.header_usage {
                // Usage analysis discovers direct includes from the compiler,
                // so it can know about headers that clang's trace omitted
                // (e.g. headers below -ftime-trace-granularity). Keep them in
                // the aggregate even when no parse-duration entry exists. The
                // duration loop already counted the units that have a trace
                // entry; count the remaining direct includes here.
                let has_parse_entry = analysis.header_parse_duration.contains_key(header);
                let header_analysis = header_analysis.entry(*header).or_insert(HeaderAnalysis {
                    parse_duration: 0,
                    num_inclusions: 0,
                    unused_units: 0,
                    forward_declarable_units: 0,
                    definition_required_units: 0,
                    inclusion_paths: BTreeMap::new(),
                });
                if !has_parse_entry {
                    header_analysis.num_inclusions += 1;
                }
                match usage {
                    crate::header_usage::HeaderUsage::Unused => {
                        header_analysis.unused_units += 1;
                    }
                    crate::header_usage::HeaderUsage::DeclarationOnly => {
                        header_analysis.forward_declarable_units += 1;
                    }
                    crate::header_usage::HeaderUsage::NeedsDefinition => {
                        header_analysis.definition_required_units += 1;
                    }
                }
            }
        }
        for analysis in per_unit_analysis.values() {
            for (header, chain_counts) in &analysis.header_inclusion_paths {
                if let Some(header_analysis) = header_analysis.get_mut(header) {
                    for (chain, count) in chain_counts {
                        *header_analysis
                            .inclusion_paths
                            .entry(chain.clone())
                            .or_insert(0) += count;
                    }
                }
            }
        }
        header_analysis
    }

    /// Returns the translation units with the longest compile durations.
    pub fn longest_unit_compilations(
        &self,
        num_items: usize,
    ) -> impl Iterator<Item = (&StringId, &UnitAnalysis)> {
        let num_items = min(self.unit_analysis.len(), num_items);
        self.unit_analysis.iter().k_largest_by(num_items, |a, b| {
            a.1.total_duration.cmp(&b.1.total_duration)
        })
    }

    /// Returns the headers with the longest parse durations.
    pub fn longest_headers_parse_duration(
        &self,
        num_items: usize,
    ) -> impl Iterator<Item = (&StringId, &HeaderAnalysis)> {
        let num_items = min(self.header_analysis.len(), num_items);
        self.header_analysis.iter().k_largest_by(num_items, |a, b| {
            a.1.parse_duration.cmp(&b.1.parse_duration)
        })
    }
}

/// Returns `true` for C/C++ translation-unit files. Everything else that is
/// entered during preprocessing is a header, including extension-less standard
/// headers such as `<vector>` or `<cassert>`.
fn is_source_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".c", ".cc", ".cpp", ".cxx", ".c++", ".cp", ".m", ".mm", ".s", ".asm",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Returns whether `header` is included directly by the unit's source file.
///
/// Direct includes have an empty prefix in `header_inclusion_paths`. When no
/// inclusion data is available (e.g. a trace without `Source` events), assume
/// the header is direct.
#[cfg(test)]
fn is_directly_included(unit: &UnitAnalysis, header: StringId) -> bool {
    match unit.header_inclusion_paths.get(&header) {
        Some(paths) => paths.keys().any(|chain| chain.is_empty()),
        None => true,
    }
}

fn lock(interner: &Mutex<Interner>) -> MutexGuard<'_, Interner> {
    interner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn intern(interner: &Mutex<Interner>, s: &str) -> StringId {
    lock(interner).intern(s)
}

fn intern_path(interner: &Mutex<Interner>, path: &str) -> StringId {
    lock(interner).intern_path(path)
}

/// Best-effort root of the project containing `build_dir`: the git top-level,
/// falling back to the nearest ancestor directory containing `.git`.
fn project_root(build_dir: &str) -> Option<String> {
    if let Ok(output) = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(build_dir)
        .output()
        && output.status.success()
        && let Ok(s) = String::from_utf8(output.stdout)
    {
        let root = s.trim();
        if Path::new(root).is_dir() {
            return Some(root.to_string());
        }
    }
    let mut dir = Path::new(build_dir);
    loop {
        if dir.join(".git").exists() {
            return Some(dir.to_string_lossy().into_owned());
        }
        dir = dir.parent()?;
    }
}

/// Analyzes one trace file and returns its analysis result.
pub fn analyze_unit(trace: &FileTrace, interner: &Mutex<Interner>) -> (StringId, UnitAnalysis) {
    let source_file = trace.source_file.as_deref().unwrap_or(&trace.trace_file);
    let source_file_id = intern_path(interner, source_file);
    let mut analysis = UnitAnalysis {
        total_duration: 0,
        frontend_duration: 0,
        backend_duration: 0,
        template_instantiation_duration: 0,
        header_parse_duration: HashMap::new(),
        header_inclusion_paths: BTreeMap::new(),
        header_usage: HashMap::new(),
        function_template_instantiations: HashMap::new(),
        class_template_instantiations: HashMap::new(),
    };
    // Extract header parse durations from the "Source" tree. Clang emits a "Source"
    // span for every entered file; every non-source file is a header, including
    // extension-less standard headers.
    if let Some(source_root_ids) = trace.trace_tree.roots.get(SOURCE) {
        let mut stack: Vec<usize> = source_root_ids.to_vec();
        while let Some(node_id) = stack.pop() {
            let node = &trace.trace_tree.nodes[node_id];
            let header_and_dur = node
                .trace
                .args
                .as_ref()
                .and_then(|args| args.detail.as_deref())
                .map(|file| file.split(':').next().unwrap_or(file))
                .filter(|file| !is_source_file(file))
                .map(|file| (file, node.trace.dur.unwrap_or(0)));
            if let Some((header, duration)) = header_and_dur {
                let header_id = intern_path(interner, header);
                analysis
                    .header_parse_duration
                    .entry(header_id)
                    .and_modify(|val| *val += duration)
                    .or_insert(duration);
            }
            stack.extend(node.children.iter().copied());
        }
    }
    let headers_parsed = !analysis.header_parse_duration.is_empty();
    if !headers_parsed {
        log::debug!(
            "Falling back to manual headers parsing duration for '{}'",
            trace.trace_file
        );
    }

    // Returns true when the node is nested inside another instantiation scope.
    // Such nodes still count as individual template instantiations, but their
    // duration must not be added to `template_instantiation_duration`, otherwise
    // nested instantiations would be double counted.
    let has_instantiation_ancestor = |node: &TraceNode| -> bool {
        let mut parent = node.parent;
        while let Some(parent_id) = parent {
            let parent_node = &trace.trace_tree.nodes[parent_id];
            let parent_name = &parent_node.trace.name;
            if parent_name == INSTANTIATE_FUNCTION
                || parent_name == INSTANTIATE_CLASS
                || parent_name == PERFORM_PENDING_INSTANTIATIONS
            {
                return true;
            }
            parent = parent_node.parent;
        }
        false
    };

    trace.trace_tree.traverse(|node| {
        if node.trace.dur.is_none() {
            return LoopControl::Continue;
        }
        let duration = node.trace.dur.unwrap_or(0);
        let name = &node.trace.name;
        if name == TOTAL_EXECUTE_COMPILER {
            analysis.total_duration = duration;
            return LoopControl::Continue;
        }
        if name == TOTAL_FRONTEND {
            analysis.frontend_duration = duration;
            return LoopControl::Continue;
        }
        if name == TOTAL_BACKEND {
            analysis.backend_duration = duration;
            return LoopControl::Continue;
        }
        if name == INSTANTIATE_FUNCTION || name == INSTANTIATE_CLASS {
            if let Some(template_name) = node
                .trace
                .args
                .as_ref()
                .and_then(|args| args.detail.as_deref())
            {
                let instantiations = if name == INSTANTIATE_FUNCTION {
                    &mut analysis.function_template_instantiations
                } else {
                    &mut analysis.class_template_instantiations
                };
                let name_id = intern(interner, template_name);
                instantiations
                    .entry(name_id)
                    .and_modify(|val| val.add(duration))
                    .or_insert_with(|| TemplateInstantiation::new(duration));
            }
            if !has_instantiation_ancestor(node) {
                analysis.template_instantiation_duration += duration;
            }
            return LoopControl::Continue;
        }
        if name == PERFORM_PENDING_INSTANTIATIONS {
            if !has_instantiation_ancestor(node) {
                analysis.template_instantiation_duration += duration;
            }
            return LoopControl::Continue;
        }
        if name == PARSE_DECL_OR_FN_DEF && !headers_parsed {
            if let Some(header) = node
                .trace
                .args
                .as_ref()
                .and_then(|args| args.detail.as_deref())
            {
                let header = header.split(':').next().unwrap_or(header);
                if !is_source_file(header) {
                    let header_id = intern_path(interner, header);
                    analysis
                        .header_parse_duration
                        .entry(header_id)
                        .and_modify(|val| *val += duration)
                        .or_insert(duration);
                }
            }
            return LoopControl::Continue;
        }
        LoopControl::Continue
    });

    // Collect inclusion paths for headers from the "Source" event tree.
    // Clang emits a "Source" span (cat = "Source") for every entered file,
    // nested inside the file that includes it. The chain from the root down
    // to a header's "Source" node is therefore its full inclusion path.
    //
    // Clang sometimes omits a "Source" span for the translation unit itself,
    // in which case the roots are already the headers included directly by it.
    // Drop the source file only when it actually is the first chain element;
    // otherwise a direct header would be dropped and its children would look
    // like direct includes.
    if let Some(source_root_ids) = trace.trace_tree.roots.get(SOURCE) {
        let mut stack: Vec<(usize, Vec<String>)> =
            source_root_ids.iter().map(|&id| (id, Vec::new())).collect();
        while let Some((node_id, mut chain)) = stack.pop() {
            let node = &trace.trace_tree.nodes[node_id];
            let file = node
                .trace
                .args
                .as_ref()
                .and_then(|args| args.detail.as_deref())
                .map(|f| f.split(':').next().unwrap_or(f).to_string());
            if let Some(file) = file {
                chain.push(file.clone());
                if !is_source_file(&file) {
                    // Prefix chain: everything between the top-level source file
                    // (when present) and this header, so the header's own name is
                    // not repeated. A direct include therefore has an empty prefix.
                    let prefix_start =
                        usize::from(chain.first().is_some_and(|f| is_source_file(f)));
                    let prefix = chain[prefix_start..chain.len() - 1].to_vec();
                    let header_id = intern_path(interner, &file);
                    let chain_ids: Vec<StringId> =
                        prefix.iter().map(|s| intern_path(interner, s)).collect();
                    analysis
                        .header_inclusion_paths
                        .entry(header_id)
                        .or_default()
                        .entry(chain_ids)
                        .and_modify(|count| *count += 1)
                        .or_insert(1);
                }
            }
            for &child in &node.children {
                stack.push((child, chain.clone()));
            }
        }
    }
    (source_file_id, analysis)
}

/// The result of analyzing a set of translation units: the interned analysis
/// plus the string table used to resolve its `u32` keys.
#[derive(Debug)]
pub struct Analysis {
    /// Stores the sorted string table.
    pub strings: Vec<String>,
    /// Project root the paths in `strings` are relative to, if known.
    pub root: Option<String>,
    /// Stores the analysis results.
    pub result: AnalysisResult,
}

impl Analysis {
    /// Resolve an interned string id to its label.
    pub fn resolve(&self, id: StringId) -> &str {
        id.resolve(&self.strings)
    }

    /// Look up the id for an interned string.
    pub fn id_of(&self, s: &str) -> Option<StringId> {
        self.strings
            .binary_search_by(|x| x.as_str().cmp(s))
            .ok()
            .map(|i| StringId::from(i as u32))
    }
}

/// Analyzes the given trace files and returns the combined result.
pub fn analyze(traces: Vec<FileTrace>) -> Analysis {
    let interner = Mutex::new(Interner::default());
    let shared = &interner;
    let unit_analysis: HashMap<StringId, UnitAnalysis> = POOL.install(move || {
        traces
            .par_iter()
            .map(|trace| analyze_unit(trace, shared))
            .collect()
    });
    finalize(&interner, None, AnalysisResult::from(unit_analysis))
}

/// Intermediate result for one trace file. A module unit can have more than one
/// trace: clang <= 21 writes a frontend/PCM trace and a separate PCM-to-object
/// backend trace. `source` is a temporary PCM key for the latter until the
/// matching module source has been resolved.
struct TraceResult {
    source: String,
    fallback_source: String,
    pcm: Option<String>,
    is_primary: bool,
    unit_id: StringId,
    unit: UnitAnalysis,
}

/// Width of the current-file column in the progress bar. Keeping it fixed
/// stops the elapsed/ETA columns from shifting when file names change length.
const PROGRESS_MESSAGE_WIDTH: usize = 40;

/// Truncates a message from the left (keeping the file name visible) or pads it
/// to exactly [`PROGRESS_MESSAGE_WIDTH`] characters.
fn fixed_width_message(message: &str) -> String {
    let message = message.replace(['\n', '\r'], " ");
    let len = message.chars().count();
    if len > PROGRESS_MESSAGE_WIDTH {
        let tail: String = message
            .chars()
            .skip(len - (PROGRESS_MESSAGE_WIDTH - 1))
            .collect();
        format!("…{tail}")
    } else {
        let mut padded = message;
        padded.push_str(&" ".repeat(PROGRESS_MESSAGE_WIDTH - len));
        padded
    }
}

/// Progress reporting for one analysis phase.
///
/// Uses a live indicatif bar when stderr is a terminal. Otherwise it writes an
/// informative line for roughly every tenth of the phase, so redirected and CI
/// logs still show that work is moving.
struct PhaseProgress {
    bar: Option<indicatif::ProgressBar>,
    label: &'static str,
    len: u64,
    done: AtomicU64,
    started: Instant,
}

impl PhaseProgress {
    fn new(label: &'static str, len: usize, enabled: bool) -> Self {
        let bar = if enabled && len > 0 {
            let bar = indicatif::ProgressBar::new(len as u64);
            bar.set_style(
                indicatif::ProgressStyle::with_template(
                    "{bar:40} {pos}/{len} {msg} [{elapsed_precise}] [{eta_precise}]",
                )
                .expect("valid progress template")
                .progress_chars("=>-"),
            );
            bar.set_message(label);
            bar.enable_steady_tick(Duration::from_millis(100));
            crate::logging::set_active_bar(bar.clone());
            Some(bar)
        } else {
            None
        };
        Self {
            bar,
            label,
            len: len as u64,
            done: AtomicU64::new(0),
            started: Instant::now(),
        }
    }

    /// Shows the item that is currently being processed.
    fn start(&self, message: &str) {
        if let Some(bar) = &self.bar {
            bar.set_message(fixed_width_message(message));
        }
    }

    /// Records one finished item.
    fn inc(&self) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(bar) = &self.bar {
            bar.inc(1);
        } else if self.len >= 20 {
            let step = (self.len / 10).max(1);
            if done % step == 0 && done < self.len {
                let elapsed_s = self.started.elapsed().as_secs_f64().max(0.001);
                let percent = done * 100 / self.len;
                let rate = done as f64 / elapsed_s;
                let eta_s = (self.len - done) as f64 / rate;
                log::info!(
                    "{}: {done}/{} ({percent}%, {rate:.1}/s, {elapsed_s:.0}s elapsed, ~{eta_s:.0}s eta)",
                    self.label,
                    self.len
                );
            }
        }
    }

    fn finish(self, summary: String) {
        crate::logging::clear_active_bar();
        match self.bar {
            Some(bar) => bar.finish_with_message(summary),
            None => log::info!("{summary}"),
        }
    }
}

/// Aggregated outcomes of the header-usage compiler reruns.
#[derive(Default)]
struct HeaderUsageCounts {
    analyzed: AtomicUsize,
    skipped: AtomicUsize,
    failed: AtomicUsize,
    fallback: AtomicUsize,
}

impl HeaderUsageCounts {
    fn record(&self, outcome: crate::header_usage::HeaderUsageOutcome, used_fallback: bool) {
        use crate::header_usage::HeaderUsageOutcome;
        let counter = match outcome {
            HeaderUsageOutcome::Analyzed => &self.analyzed,
            HeaderUsageOutcome::NoDirectIncludes => &self.skipped,
            HeaderUsageOutcome::PreprocessFailed
            | HeaderUsageOutcome::AstDumpFailed
            | HeaderUsageOutcome::AstParseFailed => &self.failed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        if used_fallback {
            self.fallback.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn summary(&self) -> String {
        let analyzed = self.analyzed.load(Ordering::Relaxed);
        let skipped = self.skipped.load(Ordering::Relaxed);
        let failed = self.failed.load(Ordering::Relaxed);
        let fallback = self.fallback.load(Ordering::Relaxed);
        let mut summary =
            format!("Header usage: {analyzed} analyzed, {skipped} skipped, {failed} failed");
        if fallback > 0 {
            summary.push_str(&format!(" ({fallback} used compiler fallback)"));
        }
        if failed > 0 {
            summary.push_str("; rerun with -v for details");
        }
        summary
    }
}

/// Analyze the build directory using up to `jobs` worker threads.
///
/// Each worker thread processes one trace file completely (parse -> tree ->
/// analyze) and returns only the small per-unit result, so peak memory scales
/// with the number of worker threads.
///
/// Returns an error when the directory contains no trace files, which usually
/// means the project was built without `-ftime-trace`.
pub fn analyze_build_dir(
    build_dir: &str,
    jobs: usize,
    excludes: &[String],
    header_usage: bool,
    show_progress: bool,
) -> anyhow::Result<Analysis> {
    log::info!("Scanning {build_dir} for trace files...");
    let paths = crate::build_traces::glob_trace_paths(build_dir, excludes);
    if paths.is_empty() {
        anyhow::bail!(
            "found no *.cpp.json or *.cppm.json traces in '{build_dir}'; compile with -ftime-trace"
        );
    }
    let path_count = paths.len();
    log::info!("Found {path_count} trace file(s)");
    let root = project_root(build_dir);
    match &root {
        Some(root) => log::info!("Project root: {root}"),
        None => {
            log::warn!("Could not determine the project root; source paths may remain absolute")
        }
    }
    let compile_commands = if header_usage {
        crate::header_usage::CompileCommands::load(build_dir)
    } else {
        None
    };
    log::info!("Parsing {path_count} trace file(s) with {jobs} job(s)");
    let parse_progress = PhaseProgress::new("parsing traces", path_count, show_progress);
    let parse_started = Instant::now();
    let interner = Mutex::new(Interner::with_root(root.clone()));
    let shared = &interner;
    let root_ref = root.as_deref();
    let compile_commands_ref = &compile_commands;
    let progress_ref = &parse_progress;
    let trace_results: Vec<TraceResult> = build_pool(jobs).install(move || {
        paths
            .into_par_iter()
            .filter_map(|path| {
                let trace_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                progress_ref.start(trace_name);
                let result = (|| -> Option<TraceResult> {
                    let trace = crate::build_traces::parse_trace_file(&path)?;
                    let is_primary =
                        trace_name.ends_with(".cpp.json") || trace_name.ends_with(".cppm.json");
                    let detail = crate::build_traces::source_file_from_trace(&trace);
                    let pcm = crate::build_traces::pcm_file_from_trace(&trace);
                    let fallback_source = path.to_str()?.strip_suffix(".json")?.to_string();

                    let source = if is_primary && !detail.is_empty() && !detail.ends_with(".pcm") {
                        detail
                    } else if let Some(pcm) = &pcm {
                        if is_primary {
                            // Clang <= 21 points OptModule at the PCM for module
                            // interface units; the trace file still names the source.
                            fallback_source.clone()
                        } else {
                            // Separate PCM-generation phase trace; resolve it to the
                            // module source after all traces have been seen.
                            format!("\0pcm:{pcm}")
                        }
                    } else if !detail.is_empty() {
                        detail
                    } else if is_primary {
                        fallback_source.clone()
                    } else {
                        let stem = Path::new(&fallback_source)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or_default();
                        format!("\0stem:{stem}")
                    };

                    let trace_tree = TraceTree::from(trace.trace_events);
                    let file_trace = FileTrace {
                        trace_file: path.to_str()?.to_string(),
                        source_file: Some(source.clone()),
                        trace_tree,
                    };
                    let (unit_id, unit) = analyze_unit(&file_trace, shared);
                    Some(TraceResult {
                        source,
                        fallback_source,
                        pcm,
                        is_primary,
                        unit_id,
                        unit,
                    })
                })();
                progress_ref.inc();
                result
            })
            .collect()
    });
    let parsed_count = trace_results.len();
    let unreadable = path_count.saturating_sub(parsed_count);
    let parse_summary = if unreadable > 0 {
        format!(
            "Parsed {parsed_count} units in {:.1}s ({unreadable} unreadable trace file(s))",
            parse_started.elapsed().as_secs_f64()
        )
    } else {
        format!(
            "Parsed {parsed_count} units in {:.1}s",
            parse_started.elapsed().as_secs_f64()
        )
    };
    parse_progress.finish(parse_summary);

    // Map PCM outputs to their module source, then merge phase traces belonging
    // to the same translation unit.
    let mut pcm_sources: HashMap<String, String> = HashMap::new();
    let mut module_by_stem: HashMap<String, String> = HashMap::new();
    for result in &trace_results {
        if !result.is_primary {
            continue;
        }
        if let Some(pcm) = &result.pcm {
            pcm_sources.insert(pcm.clone(), result.source.clone());
        }
        if result.source.ends_with(".cppm")
            && let Some(stem) = Path::new(&result.source).file_stem()
        {
            module_by_stem.insert(stem.to_string_lossy().into_owned(), result.source.clone());
        }
    }

    let mut unit_analysis: HashMap<StringId, UnitAnalysis> = HashMap::new();
    for result in trace_results {
        let trace_stem = Path::new(&result.fallback_source)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let source = if let Some(pcm) = result.source.strip_prefix("\0pcm:") {
            pcm_sources
                .get(pcm)
                .or_else(|| module_by_stem.get(trace_stem))
                .cloned()
                .unwrap_or_else(|| result.fallback_source.clone())
        } else if let Some(stem) = result.source.strip_prefix("\0stem:") {
            module_by_stem
                .get(stem)
                .cloned()
                .unwrap_or_else(|| result.fallback_source.clone())
        } else {
            result.source.clone()
        };
        let unit_id = if source == result.source {
            result.unit_id
        } else {
            intern_path(shared, &source)
        };
        if let Some(unit) = unit_analysis.get_mut(&unit_id) {
            unit.merge(result.unit);
        } else {
            unit_analysis.insert(unit_id, result.unit);
        }
    }

    if header_usage {
        let mut units: Vec<(StringId, UnitAnalysis)> = unit_analysis.into_iter().collect();
        let unit_count = units.len();
        log::info!("Header usage: re-running the compiler for {unit_count} unit(s)");
        let header_started = Instant::now();
        let header_progress = PhaseProgress::new("header usage", unit_count, show_progress);
        let header_progress_ref = &header_progress;
        let counts = HeaderUsageCounts::default();
        let counts_ref = &counts;
        build_pool(jobs).install(|| {
            units.par_iter_mut().for_each(|(unit_id, unit)| {
                let source = lock(shared).resolve(*unit_id).to_string();
                header_progress_ref.start(&source);
                let result = crate::header_usage::analyze_unit_header_usage_detailed(
                    &source,
                    root_ref,
                    compile_commands_ref,
                );
                counts_ref.record(result.outcome, result.used_fallback);
                for (header, usage) in result.usage {
                    let header_id = lock(shared).intern(&header);
                    unit.header_usage.insert(header_id, usage);
                }
                header_progress_ref.inc();
            });
        });
        unit_analysis = units.into_iter().collect();
        header_progress.finish(format!(
            "{} in {:.1}s",
            counts.summary(),
            header_started.elapsed().as_secs_f64()
        ));
    }

    log::info!("Finalizing analysis of {} unit(s)", unit_analysis.len());
    let mut analysis = finalize(&interner, root, AnalysisResult::from(unit_analysis));

    // Build the CMake target graph. The durations map holds each unit's total
    // time, keyed by absolute source path.
    let mut durations: HashMap<String, i64> = HashMap::new();
    for (unit_id, unit) in &analysis.result.unit_analysis {
        let source = analysis.resolve(*unit_id);
        let absolute = match &analysis.root {
            Some(root) => format!("{}/{}", root, source),
            None => source.to_string(),
        };
        durations.insert(absolute, unit.total_duration);
    }
    log::info!("Building target graph...");
    analysis.result.targets =
        crate::targets::build(build_dir, analysis.root.as_deref(), &durations);
    match &analysis.result.targets {
        Some(graph) => log::info!(
            "Found {} target(s) and {} dependency edge(s)",
            graph.targets.len(),
            graph.edges.len()
        ),
        None => log::info!("No CMake File API or Ninja target data found"),
    }
    Ok(analysis)
}

/// Sort the string table and remap every id so that identical inputs produce
/// identical output bytes regardless of the order strings were first interned.
fn finalize(interner: &Mutex<Interner>, root: Option<String>, result: AnalysisResult) -> Analysis {
    let strings = lock(interner).take_table();
    let mut sorted = strings.clone();
    sorted.sort();
    let new_id: HashMap<&str, StringId> = sorted
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), StringId::from(i as u32)))
        .collect();
    let remap: Vec<StringId> = strings.iter().map(|s| new_id[s.as_str()]).collect();

    let remap_id = |id: StringId| remap[id.index() as usize];
    let unit_analysis = result
        .unit_analysis
        .into_iter()
        .map(|(id, mut ua)| {
            ua.header_parse_duration = ua
                .header_parse_duration
                .into_iter()
                .map(|(h, d)| (remap_id(h), d))
                .collect();
            ua.header_inclusion_paths = ua
                .header_inclusion_paths
                .into_iter()
                .map(|(h, chains)| {
                    (
                        remap_id(h),
                        chains
                            .into_iter()
                            .map(|(c, n)| (c.into_iter().map(remap_id).collect(), n))
                            .collect(),
                    )
                })
                .collect();
            ua.header_usage = ua
                .header_usage
                .into_iter()
                .map(|(h, usage)| (remap_id(h), usage))
                .collect();
            ua.function_template_instantiations = ua
                .function_template_instantiations
                .into_iter()
                .map(|(n, t)| (remap_id(n), t))
                .collect();
            ua.class_template_instantiations = ua
                .class_template_instantiations
                .into_iter()
                .map(|(n, t)| (remap_id(n), t))
                .collect();
            (remap_id(id), ua)
        })
        .collect();

    let header_analysis = result
        .header_analysis
        .into_iter()
        .map(|(id, mut ha)| {
            ha.inclusion_paths = ha
                .inclusion_paths
                .into_iter()
                .map(|(c, n)| (c.into_iter().map(remap_id).collect(), n))
                .collect();
            (remap_id(id), ha)
        })
        .collect();

    let function_template_instantiations = result
        .function_template_instantiations
        .into_iter()
        .map(|(id, t)| (remap_id(id), t))
        .collect();
    let class_template_instantiations = result
        .class_template_instantiations
        .into_iter()
        .map(|(id, t)| (remap_id(id), t))
        .collect();

    Analysis {
        strings: sorted,
        root,
        result: AnalysisResult {
            unit_analysis,
            header_analysis,
            function_template_instantiations,
            class_template_instantiations,
            targets: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_messages_have_fixed_width() {
        let short = fixed_width_message("main.cpp");
        assert_eq!(short.chars().count(), PROGRESS_MESSAGE_WIDTH);
        assert!(short.starts_with("main.cpp"));

        let long = "a/very/long/path/to/some/deeply/nested/translation-unit.cpp";
        let fitted = fixed_width_message(long);
        assert_eq!(fitted.chars().count(), PROGRESS_MESSAGE_WIDTH);
        assert!(fitted.starts_with('…'));
        assert!(fitted.ends_with("translation-unit.cpp"));
    }

    #[allow(clippy::too_many_arguments)]
    fn trace_event(
        name: &str,
        cat: Option<&str>,
        ph: &str,
        pid: i64,
        tid: i64,
        id: Option<i64>,
        ts: i64,
        dur: Option<i64>,
        detail: Option<&str>,
    ) -> TraceEvent {
        TraceEvent {
            name: name.to_string(),
            cat: cat.map(str::to_string),
            ph: ph.to_string(),
            pid,
            tid,
            id,
            ts,
            dur,
            args: detail.map(|d| TraceArgs {
                detail: Some(d.to_string()),
            }),
        }
    }

    // Complete "X" event as emitted by clang: no category, pid == tid
    fn x_event(name: &str, pid: i64, tid: i64, ts: i64, dur: i64) -> TraceEvent {
        trace_event(name, None, "X", pid, tid, None, ts, Some(dur), None)
    }

    fn x_event_detail(
        name: &str,
        pid: i64,
        tid: i64,
        ts: i64,
        dur: i64,
        detail: &str,
    ) -> TraceEvent {
        trace_event(name, None, "X", pid, tid, None, ts, Some(dur), Some(detail))
    }

    // Async "Source" begin/end events: category "Source", id 0
    fn source_begin(pid: i64, tid: i64, ts: i64, file: &str) -> TraceEvent {
        trace_event(
            "Source",
            Some("Source"),
            "b",
            pid,
            tid,
            Some(0),
            ts,
            None,
            Some(file),
        )
    }

    fn source_end(pid: i64, tid: i64, ts: i64) -> TraceEvent {
        trace_event(
            "Source",
            Some("Source"),
            "e",
            pid,
            tid,
            Some(0),
            ts,
            None,
            None,
        )
    }

    fn file_trace(source_file: Option<&str>, events: Vec<TraceEvent>) -> FileTrace {
        FileTrace {
            trace_file: "build/main.cpp.json".to_string(),
            source_file: source_file.map(str::to_string),
            trace_tree: TraceTree::from(events),
        }
    }

    fn test_build_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "build_time_insight_analyzer_{label}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_trace_file(dir: &std::path::Path, rel_path: &str, content: &str) {
        let path = dir.join(rel_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn unit_analysis(total_duration: i64) -> UnitAnalysis {
        UnitAnalysis {
            total_duration,
            frontend_duration: 0,
            backend_duration: 0,
            template_instantiation_duration: 0,
            header_parse_duration: HashMap::new(),
            header_inclusion_paths: BTreeMap::new(),
            header_usage: HashMap::new(),
            function_template_instantiations: HashMap::new(),
            class_template_instantiations: HashMap::new(),
        }
    }

    fn header_analysis(parse_duration: i64) -> HeaderAnalysis {
        HeaderAnalysis {
            parse_duration,
            num_inclusions: 1,
            unused_units: 0,
            forward_declarable_units: 0,
            definition_required_units: 0,
            inclusion_paths: BTreeMap::new(),
        }
    }

    fn analysis_result(
        function_instantiations: &[(&str, i64)],
        class_instantiations: &[(&str, i64)],
    ) -> (AnalysisResult, Interner) {
        let mut interner = Interner::default();
        let mut result = AnalysisResult {
            unit_analysis: HashMap::new(),
            header_analysis: HashMap::new(),
            function_template_instantiations: HashMap::new(),
            class_template_instantiations: HashMap::new(),
            targets: None,
        };
        for (name, dur) in function_instantiations {
            result
                .function_template_instantiations
                .insert(interner.intern(name), TemplateInstantiation::new(*dur));
        }
        for (name, dur) in class_instantiations {
            result
                .class_template_instantiations
                .insert(interner.intern(name), TemplateInstantiation::new(*dur));
        }
        (result, interner)
    }

    fn resolve(interner: &Mutex<Interner>, id: StringId) -> String {
        interner.lock().unwrap().resolve(id).to_string()
    }

    fn analyze_unit_with(trace: FileTrace) -> (Mutex<Interner>, StringId, UnitAnalysis) {
        let interner = Mutex::new(Interner::default());
        let (id, unit) = analyze_unit(&trace, &interner);
        (interner, id, unit)
    }

    #[test]
    fn template_instantiation_new_and_add() {
        let mut inst = TemplateInstantiation::new(10);
        assert_eq!(inst.total_duration, 10);
        assert_eq!(inst.num_instantiations, 1);
        inst.add(15);
        assert_eq!(inst.total_duration, 25);
        assert_eq!(inst.num_instantiations, 2);
    }

    #[test]
    fn template_instantiation_merge() {
        let mut inst = TemplateInstantiation::new(10);
        inst.merge(&TemplateInstantiation::new(20));
        assert_eq!(inst.total_duration, 30);
        assert_eq!(inst.num_instantiations, 2);
    }

    #[test]
    fn template_instantiation_average_duration() {
        let mut inst = TemplateInstantiation::new(30);
        inst.add(50);
        assert_eq!(inst.total_duration, 80);
        assert_eq!(inst.num_instantiations, 2);
        assert_eq!(inst.avg_duration(), 40);
    }

    #[test]
    fn template_instantiation_average_is_zero_when_empty() {
        let inst = TemplateInstantiation {
            total_duration: 0,
            num_instantiations: 0,
        };
        assert_eq!(inst.avg_duration(), 0);
    }

    #[test]
    fn header_analysis_average_inclusion_time() {
        let header = HeaderAnalysis {
            parse_duration: 300,
            num_inclusions: 3,
            unused_units: 0,
            forward_declarable_units: 0,
            definition_required_units: 0,
            inclusion_paths: BTreeMap::new(),
        };
        assert_eq!(header.avg_inclusion_time(), 100);
    }

    #[test]
    fn largest_template_instantiation_returns_max_by_duration() {
        let mut interner = Interner::default();
        let a = interner.intern("a");
        let b = interner.intern("b");
        let c = interner.intern("c");
        let mut unit = unit_analysis(0);
        unit.function_template_instantiations
            .insert(a, TemplateInstantiation::new(10));
        unit.function_template_instantiations
            .insert(b, TemplateInstantiation::new(30));
        unit.class_template_instantiations
            .insert(c, TemplateInstantiation::new(20));

        let (name, inst) = unit.largest_function_template_instantiation().unwrap();
        assert_eq!(interner.resolve(*name), "b");
        assert_eq!(inst.total_duration, 30);

        let (name, inst) = unit.largest_class_template_instantiation().unwrap();
        assert_eq!(interner.resolve(*name), "c");
        assert_eq!(inst.total_duration, 20);
    }

    #[test]
    fn largest_template_instantiation_is_none_when_empty() {
        assert!(
            unit_analysis(0)
                .largest_function_template_instantiation()
                .is_none()
        );
        assert!(
            unit_analysis(0)
                .largest_class_template_instantiation()
                .is_none()
        );
    }

    #[test]
    fn analysis_result_merges_template_instantiations_across_units() {
        let mut interner = Interner::default();
        let vector = interner.intern("std::vector<int>");
        let allocator = interner.intern("std::allocator");
        let map = interner.intern("std::map");
        let a_cpp = interner.intern("a.cpp");
        let b_cpp = interner.intern("b.cpp");

        let mut a = unit_analysis(100);
        a.function_template_instantiations
            .insert(vector, TemplateInstantiation::new(100));
        a.function_template_instantiations
            .insert(allocator, TemplateInstantiation::new(50));
        a.class_template_instantiations
            .insert(map, TemplateInstantiation::new(70));

        let mut b = unit_analysis(200);
        b.function_template_instantiations
            .insert(vector, TemplateInstantiation::new(200));
        b.class_template_instantiations
            .insert(map, TemplateInstantiation::new(30));

        let result = AnalysisResult::from(HashMap::from([(a_cpp, a), (b_cpp, b)]));

        let vector_inst = &result.function_template_instantiations[&vector];
        assert_eq!(vector_inst.total_duration, 300);
        assert_eq!(vector_inst.num_instantiations, 2);
        assert_eq!(
            result.function_template_instantiations[&allocator].total_duration,
            50
        );
        let map_inst = &result.class_template_instantiations[&map];
        assert_eq!(map_inst.total_duration, 100);
        assert_eq!(map_inst.num_instantiations, 2);
    }

    #[test]
    fn analysis_result_aggregates_header_parse_durations() {
        let mut interner = Interner::default();
        let a_h = interner.intern("a.h");
        let b_h = interner.intern("b.h");
        let c_h = interner.intern("c.h");
        let a_cpp = interner.intern("a.cpp");
        let b_cpp = interner.intern("b.cpp");

        let mut a = unit_analysis(0);
        a.header_parse_duration = HashMap::from([(a_h, 100), (b_h, 50)]);
        a.header_inclusion_paths
            .insert(b_h, BTreeMap::from([(vec![a_h], 1)]));
        let mut b = unit_analysis(0);
        b.header_parse_duration = HashMap::from([(a_h, 200), (c_h, 30)]);
        b.header_inclusion_paths
            .insert(b_h, BTreeMap::from([(vec![a_h], 2)]));

        let result = AnalysisResult::from(HashMap::from([(a_cpp, a), (b_cpp, b)]));

        let a_h_analysis = &result.header_analysis[&a_h];
        assert_eq!(a_h_analysis.parse_duration, 300);
        assert_eq!(a_h_analysis.num_inclusions, 2);

        let b_h_analysis = &result.header_analysis[&b_h];
        assert_eq!(b_h_analysis.parse_duration, 50);
        // b.h is included once in a.cpp and twice in b.cpp, so the count comes
        // from the inclusion chains, not from the number of TUs.
        assert_eq!(b_h_analysis.num_inclusions, 3);
        assert_eq!(b_h_analysis.inclusion_paths[&vec![a_h]], 3);

        let c_h_analysis = &result.header_analysis[&c_h];
        assert_eq!(c_h_analysis.parse_duration, 30);
        assert_eq!(c_h_analysis.num_inclusions, 1);
    }

    #[test]
    fn analysis_result_counts_each_header_inclusion_not_each_unit() {
        let mut interner = Interner::default();
        let repeated_h = interner.intern("repeated.h");
        let a_cpp = interner.intern("a.cpp");
        let b_cpp = interner.intern("b.cpp");

        // a.cpp enters the header three times, b.cpp once.
        let mut a = unit_analysis(0);
        a.header_parse_duration = HashMap::from([(repeated_h, 300)]);
        a.header_inclusion_paths
            .insert(repeated_h, BTreeMap::from([(Vec::new(), 3)]));
        let mut b = unit_analysis(0);
        b.header_parse_duration = HashMap::from([(repeated_h, 100)]);
        b.header_inclusion_paths
            .insert(repeated_h, BTreeMap::from([(Vec::new(), 1)]));

        let result = AnalysisResult::from(HashMap::from([(a_cpp, a), (b_cpp, b)]));

        let analysis = &result.header_analysis[&repeated_h];
        assert_eq!(analysis.parse_duration, 400);
        assert_eq!(analysis.num_inclusions, 4);
        assert_eq!(analysis.avg_inclusion_time(), 100);
    }

    #[test]
    fn finalize_remaps_header_usage_ids_with_string_table() {
        // Intern strings in an order that differs from their sorted order so
        // pre-sort ids differ from post-sort ids. header_usage previously kept
        // the stale pre-sort ids, so per-unit usage could not be matched back
        // to header_analysis keys.
        let mut interner = Interner::default();
        let z_cpp = interner.intern("z.cpp");
        let a_h = interner.intern("a.h");
        let b_cpp = interner.intern("b.cpp");
        let m_h = interner.intern("m.h");

        let mut u = unit_analysis(10);
        u.header_parse_duration = HashMap::from([(a_h, 5), (m_h, 9)]);
        u.header_usage = HashMap::from([
            (a_h, crate::header_usage::HeaderUsage::Unused),
            (m_h, crate::header_usage::HeaderUsage::DeclarationOnly),
        ]);
        let result = AnalysisResult::from(HashMap::from([(z_cpp, u), (b_cpp, unit_analysis(20))]));

        let analysis = finalize(&Mutex::new(interner), None, result);

        // Every header_usage key must now be a header_analysis key for the
        // same header, and still resolve to a parsed header.
        for unit in analysis.result.unit_analysis.values() {
            for h in unit.header_usage.keys() {
                assert!(
                    analysis.result.header_analysis.contains_key(h),
                    "header_usage id '{}' not remapped to a header_analysis key",
                    analysis.resolve(*h)
                );
                assert!(unit.header_parse_duration.contains_key(h));
            }
        }
    }

    #[test]
    fn longest_template_instantiations_returns_top_k() {
        let (result, interner) = analysis_result(
            &[("f1", 10), ("f2", 50), ("f3", 30)],
            &[("c1", 20), ("c2", 70)],
        );
        let mut top: Vec<_> = result.longest_template_instantiations(2).collect();
        top.sort_by_key(|x| std::cmp::Reverse(x.2.total_duration));
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, "class");
        assert_eq!(interner.resolve(*top[0].1), "c2");
        assert_eq!(top[0].2.total_duration, 70);
        assert_eq!(top[1].0, "function");
        assert_eq!(interner.resolve(*top[1].1), "f2");
        assert_eq!(top[1].2.total_duration, 50);
    }

    #[test]
    fn longest_unit_compilations_returns_top_k() {
        let mut interner = Interner::default();
        let a = interner.intern("a.cpp");
        let b = interner.intern("b.cpp");
        let c = interner.intern("c.cpp");
        let result = AnalysisResult {
            unit_analysis: HashMap::from([
                (a, unit_analysis(50)),
                (b, unit_analysis(200)),
                (c, unit_analysis(100)),
            ]),
            header_analysis: HashMap::new(),
            function_template_instantiations: HashMap::new(),
            class_template_instantiations: HashMap::new(),
            targets: None,
        };
        let mut top: Vec<_> = result.longest_unit_compilations(2).collect();
        top.sort_by_key(|x| std::cmp::Reverse(x.1.total_duration));
        assert_eq!(top.len(), 2);
        assert_eq!(interner.resolve(*top[0].0), "b.cpp");
        assert_eq!(top[0].1.total_duration, 200);
        assert_eq!(interner.resolve(*top[1].0), "c.cpp");
        assert_eq!(top[1].1.total_duration, 100);
    }

    #[test]
    fn longest_headers_parse_duration_returns_top_k() {
        let mut interner = Interner::default();
        let a = interner.intern("a.h");
        let b = interner.intern("b.h");
        let c = interner.intern("c.h");
        let result = AnalysisResult {
            unit_analysis: HashMap::new(),
            header_analysis: HashMap::from([
                (a, header_analysis(10)),
                (b, header_analysis(90)),
                (c, header_analysis(50)),
            ]),
            function_template_instantiations: HashMap::new(),
            class_template_instantiations: HashMap::new(),
            targets: None,
        };
        let mut top: Vec<_> = result.longest_headers_parse_duration(2).collect();
        top.sort_by_key(|x| std::cmp::Reverse(x.1.parse_duration));
        assert_eq!(top.len(), 2);
        assert_eq!(interner.resolve(*top[0].0), "b.h");
        assert_eq!(interner.resolve(*top[1].0), "c.h");
    }

    #[test]
    fn analyze_extracts_total_frontend_and_backend_durations() {
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                x_event("ExecuteCompiler", 1, 1, 0, 1000),
                x_event("Frontend", 1, 1, 10, 400),
                x_event("Backend", 1, 1, 500, 400),
                x_event("Total ExecuteCompiler", 1, 2, 0, 1000),
                x_event("Total Frontend", 1, 3, 0, 400),
                x_event("Total Backend", 1, 4, 0, 400),
            ],
        );
        let (interner, unit_id, unit) = analyze_unit_with(trace);
        assert_eq!(resolve(&interner, unit_id), "src/main.cpp");
        assert_eq!(unit.total_duration, 1000);
        assert_eq!(unit.frontend_duration, 400);
        assert_eq!(unit.backend_duration, 400);
    }

    #[test]
    fn analyze_counts_template_instantiations_and_skips_nested() {
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                x_event("Backend", 1, 1, 500, 400),
                x_event_detail(
                    "InstantiateFunction",
                    1,
                    1,
                    510,
                    150,
                    "std::vector<int>::push_back",
                ),
                x_event_detail(
                    "InstantiateFunction",
                    1,
                    1,
                    515,
                    40,
                    "std::allocator<int>::allocate",
                ),
                x_event_detail("InstantiateClass", 1, 1, 670, 80, "std::vector<int>"),
                x_event("PerformPendingInstantiations", 1, 1, 760, 100),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        // 150 (top-level) + 80 (class) + 100 (pending); the nested allocate is excluded
        assert_eq!(unit.template_instantiation_duration, 330);
        let push_back = &unit.function_template_instantiations
            [&intern(&interner, "std::vector<int>::push_back")];
        assert_eq!(push_back.total_duration, 150);
        assert_eq!(push_back.num_instantiations, 1);
        let allocate = &unit.function_template_instantiations
            [&intern(&interner, "std::allocator<int>::allocate")];
        assert_eq!(allocate.total_duration, 40);
        assert_eq!(allocate.num_instantiations, 1);
        let vec = &unit.class_template_instantiations[&intern(&interner, "std::vector<int>")];
        assert_eq!(vec.total_duration, 80);
        assert_eq!(vec.num_instantiations, 1);
    }

    #[test]
    fn analyze_extracts_header_parse_duration_from_source_spans() {
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                x_event("ExecuteCompiler", 1, 1, 0, 1000),
                source_begin(1, 1, 100, "src/app.h:5:1"),
                source_end(1, 1, 400),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        assert_eq!(
            unit.header_parse_duration[&intern(&interner, "src/app.h")],
            300
        );
    }

    #[test]
    fn analyze_extracts_headers_from_uncategorized_source_spans() {
        // clang 18 emits complete "Source" events without a category.
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                x_event("Frontend", 1, 1, 0, 1000),
                x_event_detail("Source", 1, 1, 100, 300, "src/app.h:5:1"),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        assert_eq!(
            unit.header_parse_duration[&intern(&interner, "src/app.h")],
            300
        );
    }

    #[test]
    fn analyze_counts_nested_and_extensionless_headers() {
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                x_event("ExecuteCompiler", 1, 1, 0, 1000),
                source_begin(1, 1, 100, "src/main.cpp"),
                source_end(1, 1, 900),
                source_begin(1, 1, 120, "cassert"),
                source_end(1, 1, 800),
                source_begin(1, 1, 130, "/usr/include/assert.h:5:1"),
                source_end(1, 1, 700),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        // The .cpp translation unit is skipped; extension-less and nested headers count
        assert!(
            !unit
                .header_parse_duration
                .contains_key(&intern(&interner, "src/main.cpp"))
        );
        assert_eq!(
            unit.header_parse_duration[&intern(&interner, "cassert")],
            680
        );
        assert_eq!(
            unit.header_parse_duration[&intern(&interner, "/usr/include/assert.h")],
            570
        );
    }

    #[test]
    fn analyze_falls_back_to_parse_events_for_headers() {
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                x_event("Frontend", 1, 1, 0, 500),
                x_event_detail(
                    "ParseDeclarationOrFunctionDefinition",
                    1,
                    1,
                    10,
                    100,
                    "lib/foo.h:3:5",
                ),
                x_event_detail(
                    "ParseDeclarationOrFunctionDefinition",
                    1,
                    1,
                    20,
                    60,
                    "lib/foo.h:12:1",
                ),
                x_event_detail(
                    "ParseDeclarationOrFunctionDefinition",
                    1,
                    1,
                    30,
                    40,
                    "src/main.cpp:5:1",
                ),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        assert_eq!(
            unit.header_parse_duration[&intern(&interner, "lib/foo.h")],
            160
        );
    }

    #[test]
    fn analyze_collects_header_inclusion_paths() {
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                source_begin(1, 1, 100, "src/main.cpp"),
                source_end(1, 1, 300),
                source_begin(1, 1, 120, "lib/a.h:10:2"),
                source_end(1, 1, 250),
                source_begin(1, 1, 130, "lib/b.h:5:1"),
                source_end(1, 1, 240),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        let a_h = intern(&interner, "lib/a.h");
        let b_h = intern(&interner, "lib/b.h");
        // a.h is included directly from the source file, so its chain is empty
        assert_eq!(
            unit.header_inclusion_paths[&a_h][&Vec::<StringId>::new()],
            1
        );
        // b.h is included via a.h, so its chain stores the prefix [a.h]
        assert_eq!(unit.header_inclusion_paths[&b_h][&vec![a_h]], 1);

        assert!(is_directly_included(&unit, a_h));
        assert!(!is_directly_included(&unit, b_h));
        // Headers without inclusion data are treated as direct.
        let unknown = intern(&interner, "lib/unknown.h");
        assert!(is_directly_included(&unit, unknown));
    }

    #[test]
    fn analyze_inclusion_paths_without_source_span() {
        // Clang sometimes omits a Source span for the translation unit itself.
        // The root Source nodes are then the directly included headers.
        let trace = file_trace(
            Some("src/main.cpp"),
            vec![
                source_begin(1, 1, 100, "lib/a.h:10:2"),
                source_begin(1, 1, 120, "lib/b.h:5:1"),
                source_end(1, 1, 250),
                source_end(1, 1, 300),
            ],
        );
        let (interner, _, unit) = analyze_unit_with(trace);
        let a_h = intern(&interner, "lib/a.h");
        let b_h = intern(&interner, "lib/b.h");
        assert_eq!(
            unit.header_inclusion_paths[&a_h][&Vec::<StringId>::new()],
            1
        );
        assert_eq!(unit.header_inclusion_paths[&b_h][&vec![a_h]], 1);
        assert!(is_directly_included(&unit, a_h));
        assert!(!is_directly_included(&unit, b_h));
    }

    #[test]
    fn analyze_uses_trace_file_when_source_file_missing() {
        let trace = file_trace(None, vec![x_event("Total ExecuteCompiler", 1, 2, 0, 100)]);
        let result = analyze(vec![trace]);
        let unit_id = result.id_of("build/main.cpp.json").unwrap();
        let unit = &result.result.unit_analysis[&unit_id];
        assert_eq!(unit.total_duration, 100);
    }

    #[test]
    fn project_root_finds_git_directory() {
        let root = std::env::temp_dir().join(format!("proj_root_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();

        let found = project_root(root.join("build").to_str().unwrap()).unwrap();
        assert_eq!(found, root.to_string_lossy());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn analyze_build_dir_relativizes_paths_against_root() {
        let root = test_build_dir("relativize_root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        let main = root.join("src/main.cpp");
        std::fs::create_dir_all(main.parent().unwrap()).unwrap();
        let json = format!(
            r#"{{
                "traceEvents": [
                    {{ "pid": 1, "tid": 1, "ts": 0, "ph": "X", "dur": 100, "name": "OptModule", "args": {{ "detail": "{}" }} }},
                    {{ "pid": 1, "tid": 1, "ts": 100, "ph": "X", "dur": 1000, "name": "Total ExecuteCompiler" }}
                ],
                "beginningOfTime": 0
            }}"#,
            main.display()
        );
        std::fs::write(root.join("build/main.cpp.json"), json).unwrap();

        let analysis =
            analyze_build_dir(root.join("build").to_str().unwrap(), 2, &[], false, false).unwrap();
        std::fs::remove_dir_all(&root).ok();

        assert!(analysis.id_of("src/main.cpp").is_some());
        assert!(analysis.id_of(main.to_str().unwrap()).is_none());
    }

    #[test]
    fn analyze_build_dir_parses_and_analyzes_trace_files() {
        let dir = test_build_dir("analyze_build_dir");
        let valid = r#"{
            "traceEvents": [
                { "pid": 7, "tid": 7, "ts": 0, "ph": "X", "dur": 1000, "name": "OptModule", "args": { "detail": "src/main.cpp" } },
                { "pid": 7, "tid": 7, "ts": 0, "ph": "X", "dur": 100, "name": "Total ExecuteCompiler" }
            ],
            "beginningOfTime": 1785441886055364
        }"#;
        let module_without_opt_module = r#"{
            "traceEvents": [
                { "pid": 7, "tid": 7, "ts": 0, "ph": "X", "dur": 200, "name": "Frontend" },
                { "pid": 7, "tid": 7, "ts": 0, "ph": "X", "dur": 250, "name": "Total ExecuteCompiler" }
            ],
            "beginningOfTime": 1785441886055364
        }"#;
        write_trace_file(&dir, "main.cpp.json", valid);
        write_trace_file(&dir, "module.cppm.json", module_without_opt_module);
        write_trace_file(&dir, "broken.cpp.json", "{ not valid json");
        write_trace_file(&dir, "ignored.json", "{}");

        let result = analyze_build_dir(dir.to_str().unwrap(), 2, &[], false, false).unwrap();
        let module_source = dir.join("module.cppm");
        let module_id = result
            .id_of(module_source.to_str().unwrap())
            .expect("module trace falls back to its file name");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(result.result.unit_analysis.len(), 2);
        let unit_id = result.id_of("src/main.cpp").unwrap();
        assert_eq!(result.result.unit_analysis[&unit_id].total_duration, 100);
        assert_eq!(result.result.unit_analysis[&module_id].total_duration, 250);
    }

    #[test]
    fn analyze_build_dir_merges_module_phase_traces() {
        let dir = test_build_dir("analyze_module_phases");
        // Clang <= 21: a PCM-producing trace and a PCM-to-object trace.
        let module_trace = r#"{
            "traceEvents": [
                { "pid": 1, "tid": 1, "ts": 0, "ph": "X", "dur": 1, "name": "OptModule", "args": { "detail": "CMakeFiles/core.dir/core.pcm" } },
                { "pid": 1, "tid": 1, "ts": 0, "ph": "X", "dur": 5, "name": "Total ExecuteCompiler" }
            ],
            "beginningOfTime": 0
        }"#;
        let pcm_trace = r#"{
            "traceEvents": [
                { "pid": 1, "tid": 1, "ts": 0, "ph": "X", "dur": 50, "name": "WriteAST", "args": { "detail": "CMakeFiles/core.dir/core.pcm" } },
                { "pid": 1, "tid": 1, "ts": 0, "ph": "X", "dur": 100, "name": "Total ExecuteCompiler" }
            ],
            "beginningOfTime": 0
        }"#;
        write_trace_file(&dir, "core.cppm.json", module_trace);
        write_trace_file(&dir, "core.json", pcm_trace);

        let result = analyze_build_dir(dir.to_str().unwrap(), 2, &[], false, false).unwrap();
        let source = dir.join("core.cppm");
        let unit_id = result
            .id_of(source.to_str().unwrap())
            .expect("module phase traces are merged under the source name");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(result.result.unit_analysis.len(), 1);
        assert_eq!(result.result.unit_analysis[&unit_id].total_duration, 105);
    }

    #[test]
    fn analyze_build_dir_errors_without_traces() {
        let dir = test_build_dir("analyze_build_dir_empty");
        std::fs::create_dir_all(&dir).unwrap();

        let err = analyze_build_dir(dir.to_str().unwrap(), 2, &[], false, false).unwrap_err();
        std::fs::remove_dir_all(&dir).ok();

        assert!(err.to_string().contains("-ftime-trace"), "got: {err}");
    }

    #[test]
    fn analysis_result_keeps_usage_only_headers() {
        let mut interner = Interner::default();
        let unused_h = interner.intern("unused.h");
        let counted_h = interner.intern("counted.h");
        let a_cpp = interner.intern("a.cpp");

        let mut unit = unit_analysis(0);
        unit.header_usage
            .insert(unused_h, crate::header_usage::HeaderUsage::Unused);
        unit.header_parse_duration = HashMap::from([(counted_h, 10)]);
        unit.header_inclusion_paths
            .insert(counted_h, BTreeMap::from([(Vec::new(), 1)]));
        unit.header_usage
            .insert(counted_h, crate::header_usage::HeaderUsage::DeclarationOnly);

        let result = AnalysisResult::from(HashMap::from([(a_cpp, unit)]));

        let unused = &result.header_analysis[&unused_h];
        assert_eq!(unused.unused_units, 1);
        assert_eq!(unused.parse_duration, 0);
        assert_eq!(unused.num_inclusions, 1);

        let counted = &result.header_analysis[&counted_h];
        assert_eq!(counted.forward_declarable_units, 1);
        assert_eq!(counted.num_inclusions, 1);
    }
}
