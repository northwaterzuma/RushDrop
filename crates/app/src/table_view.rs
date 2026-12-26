//! 高性能 egui::Painter + Galley 虚拟滚动任务表格与 UI-04 速度曲线画布。
//!
//! 仅对 `ScrollArea::show_rows` 提供的可见行区间执行文本排版与绘制，
//! 保证 5,000+ 任务列表下仍保持恒定帧时间（O(visible_rows)）。

use crate::model::TaskRecord;
use crate::theme::{format_bytes, format_eta, format_speed, palette_for_ui, snap_px, state_badge_for};
use crate::ui::AppAction;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{self, Align2, FontFamily, FontId, Pos2, Rect, Rounding, Sense, Stroke, Vec2};
use mdm_ipc::TaskState;
use std::collections::{BTreeMap, HashMap, VecDeque};

pub const COMPACT_ROW_HEIGHT: f32 = 24.0;
const HEADER_HEIGHT: f32 = 26.0;
const MIN_COL_WIDTH: f32 = 64.0;
const MAX_SPEED_SAMPLES: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSortColumn {
    Name,
    Size,
    Status,
    Speed,
    CreatedAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    pub fn flip(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CategoryCounts {
    pub all: usize,
    pub unfinished: usize,
    pub finished: usize,
    pub video: usize,
    pub music: usize,
    pub compressed: usize,
    pub documents: usize,
    pub programs: usize,
    pub main_queue: usize,
    pub sync_queue: usize,
}

impl CategoryCounts {
    pub fn for_category(&self, category: &str) -> usize {
        if category.starts_with("所有下载") {
            self.all
        } else if category.starts_with("未完成") {
            self.unfinished
        } else if category.starts_with("已完成") {
            self.finished
        } else if category.starts_with("视频") {
            self.video
        } else if category.starts_with("音乐") {
            self.music
        } else if category.starts_with("压缩包") {
            self.compressed
        } else if category.starts_with("文档") {
            self.documents
        } else if category.starts_with("程序") {
            self.programs
        } else if category.starts_with("主队列") {
            self.main_queue
        } else if category.starts_with("同步队列") {
            self.sync_queue
        } else {
            0
        }
    }
}

/// 单遍 O(N) 统计所有侧栏分类计数，取代原先每帧多次全表扫描。
pub fn compute_category_counts(tasks: &BTreeMap<String, TaskRecord>) -> CategoryCounts {
    let mut counts = CategoryCounts::default();
    for task in tasks.values() {
        counts.all += 1;
        if matches!(task.state, TaskState::Completed) {
            counts.finished += 1;
        } else if !matches!(task.state, TaskState::Cancelled) {
            counts.unfinished += 1;
        }
        if task.queue_id == "main" {
            counts.main_queue += 1;
        } else if task.queue_id == "sync" {
            counts.sync_queue += 1;
        }
        if task.category.starts_with("视频") {
            counts.video += 1;
        } else if task.category.starts_with("音乐") {
            counts.music += 1;
        } else if task.category.starts_with("压缩包") {
            counts.compressed += 1;
        } else if task.category.starts_with("文档") {
            counts.documents += 1;
        } else if task.category.starts_with("程序") {
            counts.programs += 1;
        }
    }
    counts
}

pub struct TaskTableState {
    pub sort_column: TaskSortColumn,
    pub sort_direction: SortDirection,
    /// 列宽依次对应：[文件名, 大小, 状态/进度, 速度, 剩余时间, 来源地址]
    pub col_widths: [f32; 6],
    pub search_query: String,
    pub anchor_task_id: Option<String>,
    pub speed_history: HashMap<String, VecDeque<u64>>,
    cached_key: Option<(u64, String, String, TaskSortColumn, SortDirection)>,
    cached_visible_ids: Vec<String>,
}

impl Default for TaskTableState {
    fn default() -> Self {
        Self {
            sort_column: TaskSortColumn::CreatedAt,
            sort_direction: SortDirection::Desc,
            col_widths: [240.0, 96.0, 156.0, 96.0, 74.0, 220.0],
            search_query: String::new(),
            anchor_task_id: None,
            speed_history: HashMap::new(),
            cached_key: None,
            cached_visible_ids: Vec::new(),
        }
    }
}

fn cmp_ascii_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ab = a.bytes().map(|c| c.to_ascii_lowercase());
    let mut bb = b.bytes().map(|c| c.to_ascii_lowercase());
    loop {
        match (ab.next(), bb.next()) {
            (Some(x), Some(y)) => {
                let ord = x.cmp(&y);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

fn tasks_fingerprint(tasks: &BTreeMap<String, TaskRecord>, sort_col: TaskSortColumn) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |hash: &mut u64, v: u64| {
        *hash ^= v;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut h, tasks.len() as u64);
    for t in tasks.values() {
        mix(&mut h, t.revision);
        mix(&mut h, t.state as u8 as u64);
        match sort_col {
            TaskSortColumn::Speed => mix(&mut h, t.speed_bps),
            TaskSortColumn::Size => mix(&mut h, t.total_bytes.unwrap_or(t.bytes_received)),
            _ => {}
        }
    }
    h
}

impl TaskTableState {
    pub fn record_speed(&mut self, task_id: &str, speed_bps: u64) {
        let queue = self
            .speed_history
            .entry(task_id.to_string())
            .or_insert_with(|| VecDeque::with_capacity(MAX_SPEED_SAMPLES));
        if queue.len() >= MAX_SPEED_SAMPLES {
            queue.pop_front();
        }
        queue.push_back(speed_bps);
    }

    pub fn toggle_sort(&mut self, col: TaskSortColumn) {
        if self.sort_column == col {
            self.sort_direction = self.sort_direction.flip();
        } else {
            self.sort_column = col;
            self.sort_direction = match col {
                TaskSortColumn::Name => SortDirection::Asc,
                _ => SortDirection::Desc,
            };
        }
    }
}

fn state_sort_rank(state: TaskState) -> u8 {
    match state {
        TaskState::Running => 0,
        TaskState::Finishing => 1,
        TaskState::Resolving => 2,
        TaskState::HandoffPending | TaskState::AwaitingUser | TaskState::Queued => 3,
        TaskState::Pausing | TaskState::Paused => 4,
        TaskState::Failed => 5,
        TaskState::Completed => 6,
        TaskState::Cancelling | TaskState::Cancelled => 7,
    }
}

pub fn build_sorted_visible_ids(
    tasks: &BTreeMap<String, TaskRecord>,
    category: &str,
    search_query: &str,
    sort_col: TaskSortColumn,
    sort_dir: SortDirection,
) -> Vec<String> {
    let q = search_query.trim().to_ascii_lowercase();
    let mut matched: Vec<&TaskRecord> = tasks
        .values()
        .filter(|task| crate::ui::task_matches_category(task, category))
        .filter(|task| {
            if q.is_empty() {
                return true;
            }
            task.output
                .file_name_hint
                .to_ascii_lowercase()
                .contains(&q)
                || task.source_display.to_ascii_lowercase().contains(&q)
                || task.task_id.to_ascii_lowercase().contains(&q)
        })
        .collect();

    matched.sort_by(|a, b| {
        let ord = match sort_col {
            TaskSortColumn::Name => {
                cmp_ascii_ignore_case(&a.output.file_name_hint, &b.output.file_name_hint)
            }
            TaskSortColumn::Size => {
                let sa = a.total_bytes.unwrap_or(a.bytes_received);
                let sb = b.total_bytes.unwrap_or(b.bytes_received);
                sa.cmp(&sb)
            }
            TaskSortColumn::Status => state_sort_rank(a.state).cmp(&state_sort_rank(b.state)),
            TaskSortColumn::Speed => a.speed_bps.cmp(&b.speed_bps),
            TaskSortColumn::CreatedAt => a
                .created_at_utc
                .cmp(&b.created_at_utc)
                .then_with(|| a.task_id.cmp(&b.task_id)),
        };
        match sort_dir {
            SortDirection::Asc => ord,
            SortDirection::Desc => ord.reverse(),
        }
    });

    matched.into_iter().map(|t| t.task_id.clone()).collect()
}

fn layout_ellipsized(
    ui: &egui::Ui,
    text: &str,
    font_id: FontId,
    color: egui::Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat::simple(font_id, color),
    );
    job.wrap = TextWrapping {
        max_width: max_width.max(8.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    ui.fonts(|f| f.layout_job(job))
}

fn paint_left_cell(
    ui: &egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    font_id: FontId,
    color: egui::Color32,
) {
    let avail = (rect.width() - 12.0).max(8.0);
    let galley = layout_ellipsized(ui, text, font_id, color, avail);
    let y = rect.center().y - galley.size().y * 0.5;
    painter.galley(Pos2::new(rect.left() + 6.0, y), galley, color);
}

fn paint_right_cell(
    ui: &egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    font_id: FontId,
    color: egui::Color32,
) {
    let avail = (rect.width() - 12.0).max(8.0);
    let galley = layout_ellipsized(ui, text, font_id, color, avail);
    let x = (rect.right() - 6.0 - galley.size().x).max(rect.left() + 6.0);
    let y = rect.center().y - galley.size().y * 0.5;
    painter.galley(Pos2::new(x, y), galley, color);
}

/// 绘制 IDM 经典自绘虚拟滚动表格；返回由行点击/快捷键触发的离散业务动作。
pub fn show_task_table(
    ui: &mut egui::Ui,
    tasks: &BTreeMap<String, TaskRecord>,
    selected_category: &str,
    selected_task_ids: &mut Vec<String>,
    table_state: &mut TaskTableState,
) -> Option<AppAction> {
    let mut action: Option<AppAction> = None;
    let dark_mode = ui.visuals().dark_mode;
    let pal = palette_for_ui(ui);
    let ppp = ui.ctx().pixels_per_point();
    let fp = tasks_fingerprint(tasks, table_state.sort_column);
    let cache_hit = table_state.cached_key.as_ref().is_some_and(
        |(k_fp, k_cat, k_q, k_col, k_dir)| {
            *k_fp == fp
                && k_cat == selected_category
                && k_q == &table_state.search_query
                && *k_col == table_state.sort_column
                && *k_dir == table_state.sort_direction
        },
    );
    if !cache_hit {
        table_state.cached_visible_ids = build_sorted_visible_ids(
            tasks,
            selected_category,
            &table_state.search_query,
            table_state.sort_column,
            table_state.sort_direction,
        );
        table_state.cached_key = Some((
            fp,
            selected_category.to_string(),
            table_state.search_query.clone(),
            table_state.sort_column,
            table_state.sort_direction,
        ));
    }
    let visible_ids = std::mem::take(&mut table_state.cached_visible_ids);

    let avail_width = ui.available_width().max(520.0);
    let fixed_sum: f32 = table_state.col_widths[0..5].iter().sum();
    let source_col_w = (avail_width - fixed_sum).max(table_state.col_widths[5]).max(140.0);
    let widths = [
        table_state.col_widths[0],
        table_state.col_widths[1],
        table_state.col_widths[2],
        table_state.col_widths[3],
        table_state.col_widths[4],
        source_col_w,
    ];
    let total_width: f32 = widths.iter().sum();

    // 1. 固定自绘表头（支持点击排序与分隔线拖宽）
    let (header_rect, _) =
        ui.allocate_exact_size(Vec2::new(total_width, HEADER_HEIGHT), Sense::hover());
    {
        let painter = ui.painter_at(header_rect);
        painter.rect_filled(header_rect, Rounding::ZERO, pal.header_bg);
        let border_y = snap_px(header_rect.bottom() - 0.5, ppp);
        painter.line_segment(
            [
                Pos2::new(header_rect.left(), border_y),
                Pos2::new(header_rect.right(), border_y),
            ],
            Stroke::new(1.0, pal.border),
        );

        let headers: [(&str, Option<TaskSortColumn>, bool); 6] = [
            ("文件名", Some(TaskSortColumn::Name), false),
            ("大小", Some(TaskSortColumn::Size), true),
            ("进度 / 状态", Some(TaskSortColumn::Status), false),
            ("速度", Some(TaskSortColumn::Speed), true),
            ("剩余时间", None, true),
            ("来源地址", None, false),
        ];

        let mut x = header_rect.left();
        for (idx, (label, sort_col, right_align)) in headers.iter().enumerate() {
            let w = widths[idx];
            let cell_rect = Rect::from_min_size(Pos2::new(x, header_rect.top()), Vec2::new(w, HEADER_HEIGHT));
            let title = if Some(table_state.sort_column) == *sort_col {
                let arrow = match table_state.sort_direction {
                    SortDirection::Asc => " ▲",
                    SortDirection::Desc => " ▼",
                };
                format!("{}{}", label, arrow)
            } else {
                (*label).to_string()
            };
            let font = FontId::new(12.0, FontFamily::Proportional);
            if *right_align {
                paint_right_cell(ui, &painter, cell_rect, &title, font, pal.text_primary);
            } else {
                paint_left_cell(ui, &painter, cell_rect, &title, font, pal.text_primary);
            }

            if let Some(sc) = *sort_col {
                let click_rect = cell_rect.shrink2(Vec2::new(4.0, 0.0));
                let resp = ui.interact(
                    click_rect,
                    ui.id().with(("hdr_sort", idx)),
                    Sense::click(),
                );
                if resp.clicked() {
                    table_state.toggle_sort(sc);
                }
            }

            if idx < 5 {
                let sep_x = snap_px(x + w, ppp);
                painter.line_segment(
                    [
                        Pos2::new(sep_x, header_rect.top() + 4.0),
                        Pos2::new(sep_x, header_rect.bottom() - 4.0),
                    ],
                    Stroke::new(1.0, pal.border),
                );
                let drag_rect = Rect::from_center_size(
                    Pos2::new(sep_x, header_rect.center().y),
                    Vec2::new(6.0, HEADER_HEIGHT),
                );
                let drag_resp = ui.interact(
                    drag_rect,
                    ui.id().with(("col_resize", idx)),
                    Sense::drag(),
                );
                if drag_resp.hovered() || drag_resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if drag_resp.dragged() {
                    table_state.col_widths[idx] =
                        (table_state.col_widths[idx] + drag_resp.drag_delta().x).max(MIN_COL_WIDTH);
                }
            }
            x += w;
        }
    }

    // 2. 空状态引导页
    if visible_ids.is_empty() {
        ui.add_space(28.0);
        ui.vertical_centered(|ui| {
            let is_filtered = !table_state.search_query.trim().is_empty() || !tasks.is_empty();
            ui.label(
                egui::RichText::new(if is_filtered {
                    "当前分类或搜索条件下无匹配任务"
                } else {
                    "暂无下载任务 — 粘贴直链或视频地址即可高速分段下载"
                })
                .size(14.0)
                .color(pal.text_secondary),
            );
            ui.add_space(10.0);
            if !table_state.search_query.trim().is_empty() {
                if ui.button("清空搜索条件").clicked() {
                    table_state.search_query.clear();
                }
            } else if ui.button("添加下载任务 (Ctrl+N)").clicked() {
                action = Some(AppAction::OpenAddUrl);
            }
        });
        table_state.cached_visible_ids = visible_ids;
        return action;
    }

    // 3. 虚拟滚动正文（只布局渲染 visible row_range）
    ui.push_id("task_table_scroll", |ui| {
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show_rows(ui, COMPACT_ROW_HEIGHT, visible_ids.len(), |ui, row_range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for row_idx in row_range {
                    let task_id = &visible_ids[row_idx];
                    let Some(task) = tasks.get(task_id) else {
                        continue;
                    };
                    let (row_rect, resp) = ui.allocate_exact_size(
                        Vec2::new(total_width, COMPACT_ROW_HEIGHT),
                        Sense::click(),
                    );
                    let is_selected = selected_task_ids.iter().any(|id| id == task_id);

                    let bg = if is_selected {
                        pal.row_selected_bg
                    } else if resp.hovered() {
                        pal.row_hover_bg
                    } else if row_idx % 2 == 1 {
                        pal.row_alt_bg
                    } else {
                        pal.canvas_bg
                    };

                    {
                        let painter = ui.painter_at(row_rect);
                        painter.rect_filled(row_rect, Rounding::ZERO, bg);
                        if is_selected {
                            let indicator = Rect::from_min_size(
                                row_rect.min,
                                Vec2::new(3.0, COMPACT_ROW_HEIGHT),
                            );
                            painter.rect_filled(indicator, Rounding::ZERO, pal.row_selected_bar);
                        }
                        let row_bottom = snap_px(row_rect.bottom() - 0.5, ppp);
                        painter.line_segment(
                            [
                                Pos2::new(row_rect.left(), row_bottom),
                                Pos2::new(row_rect.right(), row_bottom),
                            ],
                            Stroke::new(1.0, pal.hairline_border),
                        );

                        let prop_font = FontId::new(12.5, FontFamily::Proportional);
                        let mono_font = FontId::new(12.0, FontFamily::Monospace);

                        let mut x = row_rect.left();
                        let col_rects: [Rect; 6] = std::array::from_fn(|i| {
                            let r = Rect::from_min_size(
                                Pos2::new(x, row_rect.top()),
                                Vec2::new(widths[i], COMPACT_ROW_HEIGHT),
                            );
                            x += widths[i];
                            r
                        });

                        // Col 0: 文件名
                        paint_left_cell(
                            ui,
                            &painter,
                            col_rects[0],
                            &task.output.file_name_hint,
                            prop_font.clone(),
                            pal.text_primary,
                        );

                        // Col 1: 大小（等宽右对齐）
                        let size_text = match task.total_bytes {
                            Some(tot) if tot > 0 && task.bytes_received < tot => format!(
                                "{}/{}",
                                format_bytes(task.bytes_received),
                                format_bytes(tot)
                            ),
                            Some(tot) if tot > 0 => format_bytes(tot),
                            _ => format_bytes(task.bytes_received),
                        };
                        paint_right_cell(
                            ui,
                            &painter,
                            col_rects[1],
                            &size_text,
                            mono_font.clone(),
                            pal.text_primary,
                        );

                        // Col 2: 进度条 / 状态徽标
                        let (badge_text, badge_color) = state_badge_for(task.state, dark_mode);
                        if matches!(
                            task.state,
                            TaskState::Running | TaskState::Paused | TaskState::Finishing
                        ) {
                            let ratio = match task.total_bytes {
                                Some(tot) if tot > 0 => {
                                    (task.bytes_received as f32 / tot as f32).clamp(0.0, 1.0)
                                }
                                _ => 0.0,
                            };
                            let bar_outer = col_rects[2].shrink2(Vec2::new(6.0, 5.0));
                            let bar_rect = Rect::from_min_size(
                                Pos2::new(snap_px(bar_outer.left(), ppp), snap_px(bar_outer.top(), ppp)),
                                Vec2::new(
                                    (bar_outer.width() - 44.0).max(32.0),
                                    bar_outer.height().max(10.0),
                                ),
                            );
                            painter.rect_filled(bar_rect, Rounding::same(2.0), pal.progress_track);
                            if ratio > 0.0 {
                                let fill_rect = Rect::from_min_size(
                                    bar_rect.min,
                                    Vec2::new((bar_rect.width() * ratio).max(2.0), bar_rect.height()),
                                );
                                painter.rect_filled(fill_rect, Rounding::same(2.0), badge_color);
                            }
                            let pct_text = if task.total_bytes.is_some() {
                                format!("{:>3.0}%", ratio * 100.0)
                            } else {
                                badge_text.to_string()
                            };
                            let pct_rect = Rect::from_min_max(
                                Pos2::new(bar_rect.right() + 2.0, col_rects[2].top()),
                                col_rects[2].right_bottom(),
                            );
                            paint_right_cell(
                                ui,
                                &painter,
                                pct_rect,
                                &pct_text,
                                mono_font.clone(),
                                badge_color,
                            );
                        } else {
                            paint_left_cell(
                                ui,
                                &painter,
                                col_rects[2],
                                badge_text,
                                prop_font.clone(),
                                badge_color,
                            );
                        }

                        // Col 3: 实时速度
                        let active_speed = matches!(task.state, TaskState::Running | TaskState::Finishing);
                        let speed_str = if active_speed {
                            format_speed(task.speed_bps)
                        } else {
                            "-".to_string()
                        };
                        paint_right_cell(
                            ui,
                            &painter,
                            col_rects[3],
                            &speed_str,
                            mono_font.clone(),
                            if active_speed && task.speed_bps > 0 {
                                pal.accent_blue
                            } else {
                                pal.text_secondary
                            },
                        );

                        // Col 4: ETA
                        let eta_str = if matches!(task.state, TaskState::Running) {
                            format_eta(task.bytes_received, task.total_bytes, task.speed_bps)
                        } else {
                            "--".to_string()
                        };
                        paint_right_cell(
                            ui,
                            &painter,
                            col_rects[4],
                            &eta_str,
                            mono_font,
                            pal.text_secondary,
                        );

                        // Col 5: 脱敏来源地址
                        paint_left_cell(
                            ui,
                            &painter,
                            col_rects[5],
                            &task.source_display,
                            FontId::new(11.5, FontFamily::Proportional),
                            pal.text_secondary,
                        );
                    }

                    if resp.clicked() {
                        let modifiers = ui.input(|i| i.modifiers);
                        if modifiers.shift {
                            let anchor = table_state
                                .anchor_task_id
                                .as_deref()
                                .or_else(|| selected_task_ids.last().map(String::as_str));
                            if let Some(anchor_id) = anchor {
                                if let Some(a_idx) =
                                    visible_ids.iter().position(|id| id == anchor_id)
                                {
                                    let (lo, hi) = if a_idx <= row_idx {
                                        (a_idx, row_idx)
                                    } else {
                                        (row_idx, a_idx)
                                    };
                                    *selected_task_ids = visible_ids[lo..=hi].to_vec();
                                } else {
                                    *selected_task_ids = vec![task_id.clone()];
                                    table_state.anchor_task_id = Some(task_id.clone());
                                }
                            } else {
                                *selected_task_ids = vec![task_id.clone()];
                                table_state.anchor_task_id = Some(task_id.clone());
                            }
                        } else if modifiers.ctrl || modifiers.command {
                            if let Some(pos) = selected_task_ids.iter().position(|id| id == task_id) {
                                selected_task_ids.remove(pos);
                            } else {
                                selected_task_ids.push(task_id.clone());
                            }
                            table_state.anchor_task_id = Some(task_id.clone());
                        } else {
                            *selected_task_ids = vec![task_id.clone()];
                            table_state.anchor_task_id = Some(task_id.clone());
                        }
                    }

                    if resp.double_clicked() {
                        *selected_task_ids = vec![task_id.clone()];
                        action = Some(if task.state == TaskState::Completed {
                            AppAction::OpenSelectedFile
                        } else {
                            AppAction::OpenDownloadInfo
                        });
                    }

                    resp.context_menu(|ui| {
                        if !selected_task_ids.iter().any(|id| id == task_id) {
                            *selected_task_ids = vec![task_id.clone()];
                        }
                        if ui.button("恢复 (Resume)").clicked() {
                            action = Some(AppAction::ResumeSelected);
                            ui.close_menu();
                        }
                        if ui.button("停止 (Stop)").clicked() {
                            action = Some(AppAction::StopSelected);
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui
                            .add_enabled(
                                !task.owned_artifact_paths.is_empty(),
                                egui::Button::new("打开文件"),
                            )
                            .clicked()
                        {
                            action = Some(AppAction::OpenSelectedFile);
                            ui.close_menu();
                        }
                        if ui.button("打开所在文件夹").clicked() {
                            action = Some(AppAction::RevealSelectedFile);
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("下载信息...").clicked() {
                            action = Some(AppAction::OpenDownloadInfo);
                            ui.close_menu();
                        }
                        if ui.button("任务日志").clicked() {
                            action = Some(AppAction::OpenTaskLog);
                            ui.close_menu();
                        }
                        if ui.button("移除记录 (Delete)").clicked() {
                            action = Some(AppAction::RemoveSelected);
                            ui.close_menu();
                        }
                    });
                }
            });
    });

    table_state.cached_visible_ids = visible_ids;
    action
}

/// UI-04 自绘实时下载进度条与最近速度 Sparkline 曲线画布。
pub fn paint_task_progress_canvas(
    ui: &mut egui::Ui,
    task: &TaskRecord,
    speed_samples: Option<&VecDeque<u64>>,
) {
    let dark_mode = ui.visuals().dark_mode;
    let pal = palette_for_ui(ui);
    let ppp = ui.ctx().pixels_per_point();
    let ratio = match task.total_bytes {
        Some(tot) if tot > 0 => (task.bytes_received as f32 / tot as f32).clamp(0.0, 1.0),
        _ => 0.0,
    };
    let (badge, color) = state_badge_for(task.state, dark_mode);

    let (canvas_rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 94.0), Sense::hover());
    let painter = ui.painter_at(canvas_rect);
    painter.rect_filled(canvas_rect, Rounding::same(4.0), pal.panel_bg);
    painter.rect_stroke(
        canvas_rect,
        Rounding::same(4.0),
        Stroke::new(1.0, pal.border),
    );

    // 顶部文字指标行
    let stats = format!(
        "{} | 已接收 {} / {} | 速度 {} | 剩余 {}",
        badge,
        format_bytes(task.bytes_received),
        task.total_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "未知".to_string()),
        format_speed(task.speed_bps),
        format_eta(task.bytes_received, task.total_bytes, task.speed_bps),
    );
    painter.text(
        Pos2::new(canvas_rect.left() + 10.0, canvas_rect.top() + 10.0),
        Align2::LEFT_TOP,
        stats,
        FontId::new(12.0, FontFamily::Monospace),
        pal.text_primary,
    );

    // 进度条
    let bar_rect = Rect::from_min_size(
        Pos2::new(
            snap_px(canvas_rect.left() + 10.0, ppp),
            snap_px(canvas_rect.top() + 30.0, ppp),
        ),
        Vec2::new((canvas_rect.width() - 72.0).max(80.0), 12.0),
    );
    painter.rect_filled(bar_rect, Rounding::same(3.0), pal.progress_track);
    if ratio > 0.0 {
        let fill_rect = Rect::from_min_size(
            bar_rect.min,
            Vec2::new((bar_rect.width() * ratio).max(3.0), bar_rect.height()),
        );
        painter.rect_filled(fill_rect, Rounding::same(3.0), color);
    }
    painter.text(
        Pos2::new(canvas_rect.right() - 10.0, bar_rect.center().y),
        Align2::RIGHT_CENTER,
        format!("{:.1}%", ratio * 100.0),
        FontId::new(12.0, FontFamily::Monospace),
        color,
    );

    // 速度折线 Sparkline
    let spark_rect = Rect::from_min_max(
        Pos2::new(canvas_rect.left() + 10.0, canvas_rect.top() + 48.0),
        Pos2::new(canvas_rect.right() - 10.0, canvas_rect.bottom() - 8.0),
    );
    painter.rect_filled(spark_rect, Rounding::same(2.0), pal.canvas_bg);
    painter.rect_stroke(
        spark_rect,
        Rounding::same(2.0),
        Stroke::new(1.0, pal.hairline_border),
    );

    if let Some(samples) = speed_samples
        && samples.len() >= 2
    {
        let max_v = samples.iter().copied().max().unwrap_or(1).max(1) as f32;
        let count = samples.len();
        let pts: Vec<Pos2> = samples
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let tx = i as f32 / (count - 1) as f32;
                let ty = (*v as f32 / max_v).clamp(0.0, 1.0);
                Pos2::new(
                    spark_rect.left() + 4.0 + tx * (spark_rect.width() - 8.0),
                    spark_rect.bottom() - 4.0 - ty * (spark_rect.height() - 8.0),
                )
            })
            .collect();
        for win in pts.windows(2) {
            painter.line_segment([win[0], win[1]], Stroke::new(1.5, pal.accent_blue));
        }
        return;
    }

    painter.text(
        spark_rect.center(),
        Align2::CENTER_CENTER,
        "实时吞吐曲线（下载进行中自动绘制）",
        FontId::new(11.0, FontFamily::Proportional),
        pal.text_muted,
    );
}
