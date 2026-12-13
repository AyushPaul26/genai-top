use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::model::{NormalizedSpan, SummaryStats, TraceQuery, TraceSort, TraceSummary};
use crate::store::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Traces,
    Waterfall,
    Inspector,
    Summary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorSubTab {
    Conversation,
    ToolIo,
    CostUsage,
    RawAttrs,
}

impl InspectorSubTab {
    pub fn next(self) -> Self {
        match self {
            Self::Conversation => Self::ToolIo,
            Self::ToolIo => Self::CostUsage,
            Self::CostUsage => Self::RawAttrs,
            Self::RawAttrs => Self::Conversation,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Conversation => Self::RawAttrs,
            Self::ToolIo => Self::Conversation,
            Self::CostUsage => Self::ToolIo,
            Self::RawAttrs => Self::CostUsage,
        }
    }
}

pub type SpanKey = (String, String);

#[derive(Debug, Clone)]
pub struct WaterfallRow {
    pub span: NormalizedSpan,
    pub depth: usize,
    pub has_children: bool,
    pub is_collapsed: bool,
    pub is_stitched_root: bool,
    pub parent_key: Option<SpanKey>,
}

pub struct AppState {
    pub active_tab: ActiveTab,
    pub inspector_tab: InspectorSubTab,
    pub paused: bool,
    pub raw_mode: bool,
    pub show_help: bool,
    pub show_thinking: bool,
    pub read_only: bool,
    pub should_quit: bool,
    pub http_addr: Option<SocketAddr>,
    pub grpc_addr: Option<SocketAddr>,
    pub status_banner: Option<String>,

    // Traces view state
    pub filter_mode: bool,
    pub filter_text: String,
    pub sort: TraceSort,
    pub traces: Vec<TraceSummary>,
    pub selected_trace_idx: usize,
    pub selected_trace_id: Option<String>,

    // Waterfall view state
    pub waterfall_spans: Vec<NormalizedSpan>,
    pub waterfall_rows: Vec<WaterfallRow>,
    pub collapsed_nodes: HashSet<SpanKey>,
    pub selected_span_idx: usize,
    pub trace_start_ns: i64,
    pub trace_end_ns: i64,

    // Inspector view state
    pub inspected_span: Option<NormalizedSpan>,
    pub inspector_scroll: usize,

    // Summary view state
    pub summary: SummaryStats,
    pub summary_scroll: usize,
}

impl AppState {
    pub fn new(
        read_only: bool,
        http_addr: Option<SocketAddr>,
        grpc_addr: Option<SocketAddr>,
    ) -> Self {
        Self {
            active_tab: ActiveTab::Traces,
            inspector_tab: InspectorSubTab::Conversation,
            paused: false,
            raw_mode: false,
            show_help: false,
            show_thinking: true,
            read_only,
            should_quit: false,
            http_addr,
            grpc_addr,
            status_banner: None,
            filter_mode: false,
            filter_text: String::new(),
            sort: TraceSort::Recent,
            traces: Vec::new(),
            selected_trace_idx: 0,
            selected_trace_id: None,
            waterfall_spans: Vec::new(),
            waterfall_rows: Vec::new(),
            collapsed_nodes: HashSet::new(),
            selected_span_idx: 0,
            trace_start_ns: 0,
            trace_end_ns: 0,
            inspected_span: None,
            inspector_scroll: 0,
            summary: SummaryStats::default(),
            summary_scroll: 0,
        }
    }

    pub fn refresh_from_store(&mut self, store: &Store) {
        let query = TraceQuery {
            filter: self.filter_text.clone(),
            sort: self.sort,
            raw_mode: self.raw_mode,
            limit: None,
        };

        match store.list_traces(&query) {
            Ok(traces) => {
                self.traces = traces;
                if let Some(ref wanted) = self.selected_trace_id {
                    if let Some(pos) = self.traces.iter().position(|t| &t.trace_id == wanted) {
                        self.selected_trace_idx = pos;
                    } else if !self.traces.is_empty() {
                        self.selected_trace_idx =
                            self.selected_trace_idx.min(self.traces.len() - 1);
                        self.selected_trace_id =
                            Some(self.traces[self.selected_trace_idx].trace_id.clone());
                    } else {
                        self.selected_trace_idx = 0;
                        self.selected_trace_id = None;
                    }
                } else if !self.traces.is_empty() {
                    self.selected_trace_idx = self.selected_trace_idx.min(self.traces.len() - 1);
                    self.selected_trace_id =
                        Some(self.traces[self.selected_trace_idx].trace_id.clone());
                } else {
                    self.selected_trace_idx = 0;
                }
            }
            Err(e) => {
                self.status_banner = Some(format!("read error: {e}"));
            }
        }

        if let Ok(summary) = store.get_summary_stats(self.raw_mode) {
            self.summary = summary;
        }

        if let Some(tid) = self.selected_trace_id.clone() {
            self.load_waterfall(store, &tid);
        } else {
            self.waterfall_spans.clear();
            self.waterfall_rows.clear();
            self.inspected_span = None;
        }
    }

    pub fn load_waterfall(&mut self, store: &Store, trace_id: &str) {
        let prev_key = self
            .waterfall_rows
            .get(self.selected_span_idx)
            .map(|r| (r.span.trace_id.clone(), r.span.span_id.clone()));

        match store.get_trace_spans(trace_id, self.raw_mode) {
            Ok(spans) => {
                self.trace_start_ns = spans
                    .iter()
                    .filter(|s| s.start_time_ns > 0)
                    .map(|s| s.start_time_ns)
                    .min()
                    .unwrap_or(0);
                self.trace_end_ns = spans
                    .iter()
                    .filter(|s| s.end_time_ns > 0)
                    .map(|s| s.end_time_ns)
                    .max()
                    .unwrap_or(self.trace_start_ns);
                self.waterfall_spans = spans;
                self.rebuild_waterfall_rows(prev_key.as_ref());
                self.load_inspected_span(store);
            }
            Err(e) => {
                self.status_banner = Some(format!("waterfall error: {e}"));
            }
        }
    }

    pub fn rebuild_waterfall_rows(&mut self, preserve_key: Option<&SpanKey>) {
        self.waterfall_rows =
            build_waterfall_rows(&self.waterfall_spans, &self.collapsed_nodes, self.raw_mode);
        if self.waterfall_rows.is_empty() {
            self.selected_span_idx = 0;
            return;
        }
        if let Some(key) = preserve_key
            && let Some(pos) = self
                .waterfall_rows
                .iter()
                .position(|r| r.span.trace_id == key.0 && r.span.span_id == key.1)
        {
            self.selected_span_idx = pos;
        } else {
            self.selected_span_idx = self.selected_span_idx.min(self.waterfall_rows.len() - 1);
        }
    }

    pub fn load_inspected_span(&mut self, store: &Store) {
        let Some(row) = self.waterfall_rows.get(self.selected_span_idx) else {
            self.inspected_span = None;
            return;
        };
        if let Ok(detail) = store.get_span_detail(&row.span.trace_id, &row.span.span_id) {
            self.inspected_span = detail;
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, store: &Store) {
        // Ctrl-C always quits immediately.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        // Help modal captures Esc / ? / q to close.
        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter
            ) {
                self.show_help = false;
            }
            return;
        }

        // Filter input mode on Traces tab.
        if self.filter_mode {
            match key.code {
                KeyCode::Enter => {
                    self.filter_mode = false;
                    self.refresh_from_store(store);
                }
                KeyCode::Esc => {
                    self.filter_mode = false;
                    self.filter_text.clear();
                    self.refresh_from_store(store);
                }
                KeyCode::Backspace => {
                    self.filter_text.pop();
                    self.refresh_from_store(store);
                }
                KeyCode::Char(c) => {
                    self.filter_text.push(c);
                    self.refresh_from_store(store);
                }
                _ => {}
            }
            return;
        }

        // Global shortcuts.
        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                return;
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return;
            }
            KeyCode::Char(' ') => {
                self.paused = !self.paused;
                return;
            }
            KeyCode::Char('S') => {
                self.raw_mode = !self.raw_mode;
                self.collapsed_nodes.clear();
                self.refresh_from_store(store);
                return;
            }
            KeyCode::Char('1') => {
                self.active_tab = ActiveTab::Traces;
                return;
            }
            KeyCode::Char('2') => {
                self.active_tab = ActiveTab::Waterfall;
                if let Some(tid) = self.selected_trace_id.clone() {
                    self.load_waterfall(store, &tid);
                }
                return;
            }
            KeyCode::Char('3') => {
                self.active_tab = ActiveTab::Inspector;
                self.load_inspected_span(store);
                return;
            }
            KeyCode::Char('4') => {
                self.active_tab = ActiveTab::Summary;
                return;
            }
            _ => {}
        }

        // View-specific navigation & actions.
        match self.active_tab {
            ActiveTab::Traces => self.handle_traces_key(key, store),
            ActiveTab::Waterfall => self.handle_waterfall_key(key, store),
            ActiveTab::Inspector => self.handle_inspector_key(key),
            ActiveTab::Summary => self.handle_summary_key(key),
        }
    }

    fn handle_traces_key(&mut self, key: KeyEvent, store: &Store) {
        let len = self.traces.len();
        match key.code {
            KeyCode::Char('/') => {
                self.filter_mode = true;
            }
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                self.refresh_from_store(store);
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if len > 0 {
                    self.selected_trace_idx = (self.selected_trace_idx + 1).min(len - 1);
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if len > 0 {
                    self.selected_trace_idx = self.selected_trace_idx.saturating_sub(1);
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::Char('g') | KeyCode::Home => {
                if len > 0 {
                    self.selected_trace_idx = 0;
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if len > 0 {
                    self.selected_trace_idx = len - 1;
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::PageDown => {
                if len > 0 {
                    self.selected_trace_idx = (self.selected_trace_idx + 10).min(len - 1);
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::PageUp => {
                if len > 0 {
                    self.selected_trace_idx = self.selected_trace_idx.saturating_sub(10);
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if len > 0 {
                    self.selected_trace_idx = (self.selected_trace_idx + 10).min(len - 1);
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if len > 0 {
                    self.selected_trace_idx = self.selected_trace_idx.saturating_sub(10);
                    self.sync_selected_trace(store);
                }
            }
            KeyCode::Enter => {
                if let Some(t) = self.traces.get(self.selected_trace_idx) {
                    let tid = t.trace_id.clone();
                    self.selected_trace_id = Some(tid.clone());
                    self.selected_span_idx = 0;
                    self.load_waterfall(store, &tid);
                    self.active_tab = ActiveTab::Waterfall;
                }
            }
            _ => {}
        }
    }

    fn sync_selected_trace(&mut self, store: &Store) {
        if let Some(t) = self.traces.get(self.selected_trace_idx) {
            let tid = t.trace_id.clone();
            self.selected_trace_id = Some(tid.clone());
            self.load_waterfall(store, &tid);
        }
    }

    fn handle_waterfall_key(&mut self, key: KeyEvent, store: &Store) {
        let len = self.waterfall_rows.len();
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => {
                self.active_tab = ActiveTab::Traces;
            }
            KeyCode::Enter => {
                if !self.waterfall_rows.is_empty() {
                    self.inspector_scroll = 0;
                    self.load_inspected_span(store);
                    self.active_tab = ActiveTab::Inspector;
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if len > 0 {
                    self.selected_span_idx = (self.selected_span_idx + 1).min(len - 1);
                    self.load_inspected_span(store);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if len > 0 {
                    self.selected_span_idx = self.selected_span_idx.saturating_sub(1);
                    self.load_inspected_span(store);
                }
            }
            KeyCode::Char('g') | KeyCode::Home => {
                if len > 0 {
                    self.selected_span_idx = 0;
                    self.load_inspected_span(store);
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if len > 0 {
                    self.selected_span_idx = len - 1;
                    self.load_inspected_span(store);
                }
            }
            KeyCode::PageDown => {
                if len > 0 {
                    self.selected_span_idx = (self.selected_span_idx + 10).min(len - 1);
                    self.load_inspected_span(store);
                }
            }
            KeyCode::PageUp => {
                if len > 0 {
                    self.selected_span_idx = self.selected_span_idx.saturating_sub(10);
                    self.load_inspected_span(store);
                }
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if len > 0 {
                    self.selected_span_idx = (self.selected_span_idx + 10).min(len - 1);
                    self.load_inspected_span(store);
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if len > 0 {
                    self.selected_span_idx = self.selected_span_idx.saturating_sub(10);
                    self.load_inspected_span(store);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                if let Some(row) = self.waterfall_rows.get(self.selected_span_idx).cloned() {
                    let key = (row.span.trace_id.clone(), row.span.span_id.clone());
                    if row.has_children && !row.is_collapsed {
                        self.collapsed_nodes.insert(key.clone());
                        self.rebuild_waterfall_rows(Some(&key));
                    } else if let Some(parent_key) = row.parent_key
                        && let Some(pos) = self.waterfall_rows.iter().position(|r| {
                            r.span.trace_id == parent_key.0 && r.span.span_id == parent_key.1
                        })
                    {
                        self.selected_span_idx = pos;
                        self.load_inspected_span(store);
                    }
                }
            }
            KeyCode::Char('l') | KeyCode::Right => {
                if let Some(row) = self.waterfall_rows.get(self.selected_span_idx).cloned() {
                    let key = (row.span.trace_id.clone(), row.span.span_id.clone());
                    if self.collapsed_nodes.remove(&key) {
                        self.rebuild_waterfall_rows(Some(&key));
                    }
                }
            }
            KeyCode::Char('e') => {
                // Jump to next error span in waterfall.
                if len > 0 {
                    for offset in 1..=len {
                        let idx = (self.selected_span_idx + offset) % len;
                        if self.waterfall_rows[idx].span.is_error() {
                            self.selected_span_idx = idx;
                            self.load_inspected_span(store);
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_inspector_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => {
                self.active_tab = ActiveTab::Waterfall;
            }
            KeyCode::Tab => {
                self.inspector_tab = self.inspector_tab.next();
                self.inspector_scroll = 0;
            }
            KeyCode::BackTab => {
                self.inspector_tab = self.inspector_tab.prev();
                self.inspector_scroll = 0;
            }
            KeyCode::Char('a') => {
                self.inspector_tab = InspectorSubTab::Conversation;
                self.inspector_scroll = 0;
            }
            KeyCode::Char('b') => {
                self.inspector_tab = InspectorSubTab::ToolIo;
                self.inspector_scroll = 0;
            }
            KeyCode::Char('c') => {
                self.inspector_tab = InspectorSubTab::CostUsage;
                self.inspector_scroll = 0;
            }
            KeyCode::Char('d') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.inspector_tab = InspectorSubTab::RawAttrs;
                self.inspector_scroll = 0;
            }
            KeyCode::Char('t') => {
                self.show_thinking = !self.show_thinking;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.inspector_scroll = self.inspector_scroll.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.inspector_scroll = self.inspector_scroll.saturating_sub(1);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.inspector_scroll = 0;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.inspector_scroll = usize::MAX / 4;
            }
            KeyCode::PageDown => {
                self.inspector_scroll = self.inspector_scroll.saturating_add(12);
            }
            KeyCode::PageUp => {
                self.inspector_scroll = self.inspector_scroll.saturating_sub(12);
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.inspector_scroll = self.inspector_scroll.saturating_add(12);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.inspector_scroll = self.inspector_scroll.saturating_sub(12);
            }
            _ => {}
        }
    }

    fn handle_summary_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.summary_scroll = self.summary_scroll.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.summary_scroll = self.summary_scroll.saturating_sub(1);
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.summary_scroll = 0;
            }
            _ => {}
        }
    }
}

/// Builds a flattened DFS tree of `WaterfallRow`s keyed by `(trace_id, span_id)` (Amendment 2).
pub fn build_waterfall_rows(
    spans: &[NormalizedSpan],
    collapsed: &HashSet<SpanKey>,
    raw_mode: bool,
) -> Vec<WaterfallRow> {
    if spans.is_empty() {
        return Vec::new();
    }

    let by_key: HashMap<SpanKey, usize> = spans
        .iter()
        .enumerate()
        .map(|(i, s)| ((s.trace_id.clone(), s.span_id.clone()), i))
        .collect();

    let mut children_map: HashMap<Option<SpanKey>, Vec<usize>> = HashMap::new();
    let mut parent_of: Vec<Option<SpanKey>> = vec![None; spans.len()];

    for (idx, span) in spans.iter().enumerate() {
        let mut resolved_parent: Option<SpanKey> = None;

        if !span.parent_span_id.is_empty() {
            let native_key = (span.trace_id.clone(), span.parent_span_id.clone());
            if by_key.contains_key(&native_key)
                && native_key != (span.trace_id.clone(), span.span_id.clone())
            {
                resolved_parent = Some(native_key);
            }
        }

        if resolved_parent.is_none()
            && !raw_mode
            && let (Some(pt), Some(ps)) = (
                span.stitched_parent_trace_id.as_ref(),
                span.stitched_parent_span_id.as_ref(),
            )
        {
            let stitch_key = (pt.clone(), ps.clone());
            if by_key.contains_key(&stitch_key)
                && stitch_key != (span.trace_id.clone(), span.span_id.clone())
            {
                resolved_parent = Some(stitch_key);
            }
        }

        parent_of[idx] = resolved_parent.clone();
        children_map.entry(resolved_parent).or_default().push(idx);
    }

    for list in children_map.values_mut() {
        list.sort_by(|&a, &b| {
            spans[a]
                .start_time_ns
                .cmp(&spans[b].start_time_ns)
                .then_with(|| spans[a].span_id.cmp(&spans[b].span_id))
        });
    }

    let mut rows = Vec::with_capacity(spans.len());
    let mut visited: HashSet<SpanKey> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        idx: usize,
        depth: usize,
        spans: &[NormalizedSpan],
        parent_of: &[Option<SpanKey>],
        children_map: &HashMap<Option<SpanKey>, Vec<usize>>,
        collapsed: &HashSet<SpanKey>,
        raw_mode: bool,
        visited: &mut HashSet<SpanKey>,
        rows: &mut Vec<WaterfallRow>,
    ) {
        let span = &spans[idx];
        let key = (span.trace_id.clone(), span.span_id.clone());
        if !visited.insert(key.clone()) {
            return;
        }
        let child_indices = children_map.get(&Some(key.clone()));
        let has_children = child_indices.is_some_and(|c| !c.is_empty());
        let is_collapsed = has_children && collapsed.contains(&key);
        let is_stitched_root = !raw_mode && span.stitched_parent_span_id.is_some();

        rows.push(WaterfallRow {
            span: span.clone(),
            depth,
            has_children,
            is_collapsed,
            is_stitched_root,
            parent_key: parent_of[idx].clone(),
        });

        if !is_collapsed {
            if let Some(children) = child_indices {
                for &c_idx in children {
                    dfs(
                        c_idx,
                        depth + 1,
                        spans,
                        parent_of,
                        children_map,
                        collapsed,
                        raw_mode,
                        visited,
                        rows,
                    );
                }
            }
        } else if let Some(children) = child_indices {
            // Mark collapsed descendants as visited so the cycle safety-net does not re-emit them.
            fn mark_hidden(
                idx: usize,
                spans: &[NormalizedSpan],
                children_map: &HashMap<Option<SpanKey>, Vec<usize>>,
                visited: &mut HashSet<SpanKey>,
            ) {
                let s = &spans[idx];
                let k = (s.trace_id.clone(), s.span_id.clone());
                if !visited.insert(k.clone()) {
                    return;
                }
                if let Some(ch) = children_map.get(&Some(k)) {
                    for &c in ch {
                        mark_hidden(c, spans, children_map, visited);
                    }
                }
            }
            for &c_idx in children {
                mark_hidden(c_idx, spans, children_map, visited);
            }
        }
    }

    if let Some(roots) = children_map.get(&None) {
        for &root_idx in roots {
            dfs(
                root_idx,
                0,
                spans,
                &parent_of,
                &children_map,
                collapsed,
                raw_mode,
                &mut visited,
                &mut rows,
            );
        }
    }

    // Safety net: include any unvisited spans (e.g., broken parent cycle) at depth 0.
    for (idx, span) in spans.iter().enumerate() {
        let key = (span.trace_id.clone(), span.span_id.clone());
        if !visited.contains(&key) {
            dfs(
                idx,
                0,
                spans,
                &parent_of,
                &children_map,
                collapsed,
                raw_mode,
                &mut visited,
                &mut rows,
            );
        }
    }

    rows
}
