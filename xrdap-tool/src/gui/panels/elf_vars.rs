//! 左下：ELF 文件和变量搜索、添加到监视表。ELF 在后台线程里读，界面不卡。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;

use eframe::egui::{self, RichText};
use xrdap::expr::Resolver;
use xrdap::lang::tr;
use xrdap::trf;
use xrdap::types::{Member, ScalarKind, SymbolTable, Type, TypeId};

use crate::gui::app::App;
use crate::gui::model::{
    is_system_var, MatchRow, TreeMatches, VarRow, VarTree, Watch, KEEP_S, MAX_POINTS,
};
use crate::gui::plot::MAX_CHARTS;
use crate::gui::series::Series;
use crate::gui::theme;
use crate::gui::widgets::{fill_width, right_to_left_row};

/// 后台读完的 ELF：路径，和符号表加变量表，或读失败的原因。
pub(crate) type ElfLoaded = (PathBuf, Result<(SymbolTable, Vec<VarRow>), String>);

/// 保存在设置里的一个监视项：名字、分频、是否画曲线、画在第几张图。
pub(crate) struct SavedWatch {
    pub(crate) name: String,
    pub(crate) div: u16,
    pub(crate) show: bool,
    pub(crate) chart: u8,
}

impl SavedWatch {
    pub(crate) fn of(w: &Watch) -> Self {
        Self {
            name: w.target.name.clone(),
            div: w.div,
            show: w.show,
            chart: w.chart,
        }
    }

    /// 设置里的一行：名字、分频、是否画、第几张图，用制表符隔开。
    pub(crate) fn line(&self) -> String {
        let show = u8::from(self.show);
        format!("{}\t{}\t{show}\t{}", self.name, self.div, self.chart)
    }

    pub(crate) fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split('\t');
        Some(Self {
            name: parts.next().filter(|n| !n.is_empty())?.to_string(),
            div: parts.next().and_then(|d| d.parse().ok()).unwrap_or(1),
            show: parts.next() != Some("0"),
            chart: parts.next().and_then(|c| c.parse().ok()).unwrap_or(1),
        })
    }
}

fn var_rows(syms: &SymbolTable) -> Vec<VarRow> {
    let mut vars: Vec<VarRow> = syms
        .vars
        .values()
        .flatten()
        .map(|v| {
            let root_ty = node_ty(syms, v.ty);
            let is_pointer = is_pointer_node(syms, &root_ty);
            VarRow {
                name: v.name.clone(),
                lower: v.name.to_lowercase(),
                addr: v.addr,
                ty: syms.name_of(v.ty),
                ty_id: v.ty,
                expandable: !node_children(syms, &root_ty).is_empty(),
                is_pointer,
                size: syms.size_of(v.ty),
                system: is_system_var(&v.name, &v.unit),
            }
        })
        .collect();
    vars.sort_by(|a, b| a.name.cmp(&b.name).then(a.addr.cmp(&b.addr)));
    vars
}

/// 成员树里的一个节点类型：一个真的 TypeId，或者还没取完下标的数组。
///
/// A node type in the member tree: a real TypeId, or an array with dimensions left to index.
#[derive(Clone)]
enum NodeTy {
    Ty(TypeId),
    /// 逐维取下标：`dims` 是还没用掉的那几维
    Arr {
        elem: TypeId,
        dims: Vec<Option<u64>>,
    },
}

/// 展开 typedef、const/volatile 之类不改变访问的包装，得到真正的类型；只有声明的结构体换成
/// 别的编译单元里的完整定义，和读写变量时一样。
fn effective(syms: &SymbolTable, id: TypeId) -> TypeId {
    syms.complete(id)
}

/// 判断节点是不是指针（含 typedef / const / volatile 包装的指针和 C++ 引用）。
fn is_pointer_node(syms: &SymbolTable, ty: &NodeTy) -> bool {
    match ty {
        NodeTy::Ty(id) => matches!(syms.get(effective(syms, *id)), Type::Pointer { .. }),
        NodeTy::Arr { .. } => false,
    }
}

/// 一个变量或成员的类型，数组转成 [`NodeTy::Arr`]。
fn node_ty(syms: &SymbolTable, id: TypeId) -> NodeTy {
    match syms.get(effective(syms, id)) {
        Type::Array { elem, dims } => NodeTy::Arr {
            elem: *elem,
            dims: dims.clone(),
        },
        _ => NodeTy::Ty(id),
    }
}

fn node_size(syms: &SymbolTable, ty: &NodeTy) -> Option<u64> {
    match ty {
        NodeTy::Ty(id) => syms.size_of(*id),
        NodeTy::Arr { elem, dims } => {
            let mut n = syms.size_of(*elem)?;
            for d in dims {
                n = n.checked_mul((*d)?)?;
            }
            Some(n)
        }
    }
}

fn node_name(syms: &SymbolTable, ty: &NodeTy) -> String {
    match ty {
        NodeTy::Ty(id) => syms.name_of(*id),
        NodeTy::Arr { elem, dims } => {
            let mut s = syms.name_of(*elem);
            for d in dims {
                match d {
                    Some(n) => s.push_str(&format!("[{n}]")),
                    None => s.push_str("[]"),
                }
            }
            s
        }
    }
}

/// 成员树里的一个子节点。
struct ChildNode {
    /// 追加到父表达式后面的后缀（`.name`、`->name` 或 `[i]`）
    suffix: String,
    ty: NodeTy,
    bit_field: bool,
    /// 相对父对象（或解引用后的目标对象）的字节偏移
    offset: Option<u64>,
    /// 该节点是否通过指针 `->` 访问
    via_pointer: bool,
}

/// 数组最多展开这么多个元素，再多的只提示数量。
const MAX_ARRAY_ROWS: u64 = 64;
/// 筛选结果最多列出这么多项。
const MAX_MATCHES: usize = 300;
/// 一次勾选整个结构体/数组时最多展开的叶成员数（与 Resolver::expand_limit 一致）。
const MAX_SELECT_LEAVES: usize = 256;
/// 成员树的深度上限，防止递归回到自己（例如自引用指针链）。
const MAX_DEPTH: usize = 24;

/// 匿名 struct/union 成员和 C++ 基类没有名字，它的字段可以直接访问，所以把字段平铺到当前层，
/// 并累加基类/匿名结构体本身的字节偏移。
fn push_members(
    syms: &SymbolTable,
    members: &[Member],
    sep: &str,
    base_offset: u64,
    via_pointer: bool,
    out: &mut Vec<ChildNode>,
    depth: usize,
) {
    for m in members {
        let abs_off = base_offset.saturating_add(m.offset);
        if let Some(n) = &m.name {
            // 编译器生成的成员（虚函数表指针 _vptr.Port）名字里有点，写不成表达式
            if n.contains('.') {
                continue;
            }
            out.push(ChildNode {
                suffix: format!("{sep}{n}"),
                ty: node_ty(syms, m.ty),
                bit_field: m.bit_size.is_some(),
                offset: Some(abs_off),
                via_pointer,
            });
        } else if depth < 8 {
            if let Type::Struct {
                members: sub,
                declaration: false,
                ..
            } = syms.get(effective(syms, m.ty))
            {
                push_members(syms, sub, sep, abs_off, via_pointer, out, depth + 1);
            }
        }
    }
}

/// 一个节点的子节点：结构体/类/联合体成员、数组元素，以及指向结构体/类/联合体的指针（按 `->` 展开）。
/// 空表示这是叶子。
fn node_children(syms: &SymbolTable, ty: &NodeTy) -> Vec<ChildNode> {
    let mut out = Vec::new();
    match ty {
        NodeTy::Arr { elem, dims } => {
            let Some(n) = dims.first().copied().flatten() else {
                return out;
            };
            let rest: Vec<Option<u64>> = dims.iter().skip(1).copied().collect();
            let elem_template = if rest.is_empty() {
                NodeTy::Ty(*elem)
            } else {
                NodeTy::Arr {
                    elem: *elem,
                    dims: rest.clone(),
                }
            };
            let stride = node_size(syms, &elem_template);
            for i in 0..n.min(MAX_ARRAY_ROWS) {
                let child = if rest.is_empty() {
                    NodeTy::Ty(*elem)
                } else {
                    NodeTy::Arr {
                        elem: *elem,
                        dims: rest.clone(),
                    }
                };
                out.push(ChildNode {
                    suffix: format!("[{i}]"),
                    ty: child,
                    bit_field: false,
                    offset: stride.and_then(|s| s.checked_mul(i)),
                    via_pointer: false,
                });
            }
        }
        NodeTy::Ty(id) => match syms.get(effective(syms, *id)) {
            Type::Struct {
                members,
                declaration: false,
                ..
            } => push_members(syms, members, ".", 0, false, &mut out, 0),
            Type::Array { elem, dims } => {
                return node_children(
                    syms,
                    &NodeTy::Arr {
                        elem: *elem,
                        dims: dims.clone(),
                    },
                )
            }
            Type::Pointer {
                target: Some(t), ..
            } => {
                if let Type::Struct {
                    members,
                    declaration: false,
                    ..
                } = syms.get(effective(syms, *t))
                {
                    push_members(syms, members, "->", 0, true, &mut out, 0);
                }
            }
            _ => {}
        },
    }
    out
}

/// 收集某节点下可勾选的叶成员（用于结构体/数组行的“全选/取消子项”复选框）。
/// 遇到子指针时不继续解引用，防止自引用结构无限递归或误选指针目标；根节点本身是指针时
/// 允许展开 1 跳 `->` 成员。
fn collect_selectable_leaves(
    syms: &SymbolTable,
    path: &str,
    ty: &NodeTy,
    follow_pointer: bool,
    depth: usize,
    out: &mut Vec<String>,
) -> bool {
    if out.len() >= MAX_SELECT_LEAVES || depth >= MAX_DEPTH {
        return out.len() >= MAX_SELECT_LEAVES;
    }
    if is_pointer_node(syms, ty) && !follow_pointer {
        out.push(path.to_string());
        return out.len() >= MAX_SELECT_LEAVES;
    }
    let children = node_children(syms, ty);
    if children.is_empty() {
        out.push(path.to_string());
        return out.len() >= MAX_SELECT_LEAVES;
    }
    let mut clipped = false;
    for child in children {
        if child.bit_field {
            continue;
        }
        let child_path = format!("{path}{}", child.suffix);
        if is_pointer_node(syms, &child.ty) {
            // 指针本身作为可选叶子，不顺着父级全选展开它的目标对象
            out.push(child_path);
            if out.len() >= MAX_SELECT_LEAVES {
                return true;
            }
            continue;
        }
        clipped |= collect_selectable_leaves(syms, &child_path, &child.ty, false, depth + 1, out);
        if out.len() >= MAX_SELECT_LEAVES {
            return true;
        }
    }
    clipped
}

fn format_offset(offset: Option<u64>, via_pointer: bool) -> String {
    match (offset, via_pointer) {
        (Some(o), true) => format!("→+0x{o:X}"),
        (Some(o), false) => format!("+0x{o:X}"),
        (None, _) => String::new(),
    }
}

/// 成员树里“已加”标记、偏移和类型名列的宽度。
const ADDED_COL: f32 = 36.0;
const OFFSET_COL: f32 = 58.0;
const TYPE_COL: f32 = 135.0;

struct TreeRowParams<'a> {
    label: &'a str,
    hover: &'a str,
    tyname: &'a str,
    offset_text: &'a str,
    already_added: bool,
    add_tip: Option<&'a str>,
    /// 勾选状态：`None` 表示不可勾选（如位域）
    check: Option<(bool, bool, &'a str)>,
    /// 点中文字标签时也切换勾选
    label_toggles: bool,
}

struct TreeRowOut {
    add_clicked: bool,
    check_toggled: bool,
}

/// 成员树和筛选结果的一行：左侧勾选框和名字，右侧已加标记、偏移、类型名和“+”快速添加。
fn tree_row(ui: &mut egui::Ui, p: TreeRowParams<'_>) -> TreeRowOut {
    let mut out = TreeRowOut {
        add_clicked: false,
        check_toggled: false,
    };
    let h = ui.spacing().interact_size.y;
    // 右边留出滚动条的宽度：浮动的滚动条盖在内容上，会挡住“+”
    let bar = ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_outer_margin + 4.0;
    ui.allocate_ui_with_layout(
        egui::vec2((ui.available_width() - bar).max(0.0), h),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let slot = egui::vec2(20.0, h);
            match p.add_tip {
                Some(tip) => {
                    let plus = egui::Button::new("+").frame(false);
                    out.add_clicked = ui.add_sized(slot, plus).on_hover_text(tip).clicked();
                }
                None => {
                    ui.allocate_space(slot);
                }
            }
            ui.allocate_ui_with_layout(
                egui::vec2(TYPE_COL, h),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_width(TYPE_COL);
                    ui.add(
                        egui::Label::new(RichText::new(p.tyname).weak().small())
                            .truncate()
                            .selectable(false),
                    )
                    .on_hover_text(p.tyname);
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(OFFSET_COL, h),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.set_width(OFFSET_COL);
                    if !p.offset_text.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(p.offset_text).monospace().weak().small(),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    }
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ADDED_COL, h),
                egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                |ui| {
                    ui.set_width(ADDED_COL);
                    if p.already_added {
                        ui.label(
                            RichText::new(tr("Added", "已加"))
                                .small()
                                .color(theme::Palette::current(ui).pass),
                        );
                    }
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width().max(0.0), h),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if let Some((mut checked, indeterminate, tip)) = p.check {
                        let resp = ui
                            .add(
                                egui::Checkbox::without_text(&mut checked)
                                    .indeterminate(indeterminate),
                            )
                            .on_hover_text(tip);
                        if resp.changed() {
                            out.check_toggled = true;
                        }
                    } else {
                        ui.allocate_space(egui::vec2(20.0, h));
                    }
                    let sense = if p.label_toggles && p.check.is_some() {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    };
                    let lbl = ui
                        .add(
                            egui::Label::new(p.label)
                                .truncate()
                                .selectable(false)
                                .sense(sense),
                        )
                        .on_hover_text(p.hover);
                    if p.label_toggles && p.check.is_some() && lbl.clicked() {
                        out.check_toggled = true;
                    }
                },
            );
        },
    );
    out
}

/// 画树时的上下文：符号表、能否添加（采样时不能）、已加集合、勾选集合和本帧动作。
struct TreeCtx<'a> {
    syms: &'a SymbolTable,
    existing: &'a HashSet<&'a str>,
    selected: &'a mut std::collections::BTreeSet<String>,
    editable: bool,
    add: Option<String>,
    /// 可展开那一行里展开三角占的宽度，叶子空出同样宽度让名字对齐；画根节点时量出来
    toggle_w: f32,
}

#[derive(Clone, Copy)]
struct NodePos {
    offset: Option<u64>,
    via_pointer: bool,
    depth: usize,
}

impl TreeCtx<'_> {
    /// 画成员树的这一层。`path` 是从根变量算起的完整表达式。
    fn node(&mut self, ui: &mut egui::Ui, path: &str, label: &str, ty: NodeTy, pos: NodePos) {
        let cur_offset = pos.offset;
        let via_pointer = pos.via_pointer;
        let depth = pos.depth;
        let tyname = node_name(self.syms, &ty);
        let is_ptr = is_pointer_node(self.syms, &ty);
        let children = node_children(self.syms, &ty);
        let toggle_w = self.toggle_w;
        let offset_text = if depth == 0 {
            String::new()
        } else {
            format_offset(cur_offset, via_pointer)
        };
        let hover = match (depth == 0, cur_offset, via_pointer) {
            (true, _, _) if is_ptr => format!(
                "{path}  ({tyname})  {}",
                tr("pointer, expand for ->", "指针，可按 -> 展开")
            ),
            (true, _, _) => format!("{path}  ({tyname})"),
            (false, Some(o), true) => {
                format!(
                    "{path}  ({tyname})  {} +0x{o:X}",
                    tr("deref offset", "解引用偏移")
                )
            }
            (false, Some(o), false) => {
                format!("{path}  ({tyname})  {} +0x{o:X}", tr("offset", "偏移"))
            }
            (false, None, _) => format!("{path}  ({tyname})"),
        };

        if children.is_empty() || depth >= MAX_DEPTH {
            let add_tip = trf!("Add {path}", "添加 {path}");
            let check_tip = if is_ptr {
                tr("Select pointer address itself", "勾选指针本身（地址）")
            } else {
                tr("Select to batch add", "勾选以便批量添加")
            };
            let checked = self.selected.contains(path);
            let already = self.existing.contains(path);
            ui.horizontal(|ui| {
                ui.add_space(toggle_w);
                let res = tree_row(
                    ui,
                    TreeRowParams {
                        label,
                        hover: &hover,
                        tyname: &tyname,
                        offset_text: &offset_text,
                        already_added: already,
                        add_tip: self.editable.then_some(add_tip.as_str()),
                        check: self.editable.then_some((checked, false, check_tip)),
                        label_toggles: true,
                    },
                );
                if res.add_clicked {
                    self.add = Some(path.to_string());
                }
                if res.check_toggled {
                    if checked {
                        self.selected.remove(path);
                    } else {
                        self.selected.insert(path.to_string());
                    }
                }
            });
            return;
        }

        let (check_info, group_leaves) = if is_ptr && depth > 0 {
            let checked = self.selected.contains(path);
            (
                self.editable.then_some((
                    checked,
                    false,
                    tr(
                        "Select pointer address itself; expand arrow for -> members",
                        "勾选指针本身（地址）；点左侧箭头展开 -> 成员",
                    ),
                )),
                None,
            )
        } else {
            let mut leaves = Vec::new();
            let capped =
                collect_selectable_leaves(self.syms, path, &ty, depth == 0, 0, &mut leaves);
            let count = leaves.iter().filter(|p| self.selected.contains(*p)).count();
            let all = !leaves.is_empty() && count == leaves.len();
            let partial = count > 0 && count < leaves.len();
            let tip = if capped {
                tr(
                    "Select/deselect up to 256 non-pointer members under this node",
                    "勾选/取消此节点下的前 256 个非指针叶成员",
                )
            } else {
                tr(
                    "Select/deselect all non-pointer members under this node",
                    "勾选/取消此节点下的全部非指针叶成员",
                )
            };
            (
                (self.editable && !leaves.is_empty()).then_some((all, partial, tip)),
                Some((leaves, all)),
            )
        };

        let add_tip = if is_ptr {
            trf!("Add pointer {path} itself", "添加指针 {path} 本身（地址）")
        } else {
            trf!("Add all members of {path}", "添加 {path} 的全部成员")
        };
        let already = is_ptr && self.existing.contains(path);
        let id = ui.make_persistent_id(("var_tree_node", path));
        let left = ui.cursor().left();
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, depth == 0)
            .show_header(ui, |ui| {
                self.toggle_w = ui.cursor().left() - left;
                let res = tree_row(
                    ui,
                    TreeRowParams {
                        label,
                        hover: &hover,
                        tyname: &tyname,
                        offset_text: &offset_text,
                        already_added: already,
                        add_tip: self.editable.then_some(add_tip.as_str()),
                        check: check_info,
                        label_toggles: false,
                    },
                );
                if res.add_clicked {
                    self.add = Some(path.to_string());
                }
                if res.check_toggled {
                    match group_leaves {
                        Some((leaves, all)) => {
                            if all {
                                for p in leaves {
                                    self.selected.remove(&p);
                                }
                            } else {
                                for p in leaves {
                                    self.selected.insert(p);
                                }
                            }
                        }
                        None => {
                            if self.selected.contains(path) {
                                self.selected.remove(path);
                            } else {
                                self.selected.insert(path.to_string());
                            }
                        }
                    }
                }
            })
            .body(|ui| {
                if let NodeTy::Arr { dims, .. } = &ty {
                    if let Some(n) = dims.first().copied().flatten() {
                        if n > MAX_ARRAY_ROWS {
                            ui.label(
                                RichText::new(trf!(
                                    "Only the first {MAX_ARRAY_ROWS} of {n} elements are listed",
                                    "只列出前 {MAX_ARRAY_ROWS} 个元素，共 {n} 个"
                                ))
                                .weak()
                                .small(),
                            );
                        }
                    }
                }
                for child in children {
                    let child_label = child
                        .suffix
                        .strip_prefix("->")
                        .map(|s| format!("→{s}"))
                        .or_else(|| child.suffix.strip_prefix('.').map(str::to_string))
                        .unwrap_or_else(|| child.suffix.clone());
                    if child.bit_field {
                        ui.horizontal(|ui| {
                            ui.add_space(toggle_w);
                            tree_row(
                                ui,
                                TreeRowParams {
                                    label: &child_label,
                                    hover: tr(
                                        "Bit field, cannot be read alone",
                                        "位域，不能单独读",
                                    ),
                                    tyname: tr("bit field", "位域"),
                                    offset_text: &format_offset(child.offset, child.via_pointer),
                                    already_added: false,
                                    add_tip: None,
                                    check: None,
                                    label_toggles: false,
                                },
                            );
                        });
                        continue;
                    }
                    let child_path = format!("{path}{}", child.suffix);
                    let next_offset = if child.via_pointer {
                        child.offset
                    } else {
                        cur_offset
                            .zip(child.offset)
                            .map(|(b, o)| b.saturating_add(o))
                    };
                    let next_via_ptr = via_pointer || child.via_pointer;
                    self.node(
                        ui,
                        &child_path,
                        &child_label,
                        child.ty,
                        NodePos {
                            offset: next_offset,
                            via_pointer: next_via_ptr,
                            depth: depth + 1,
                        },
                    );
                }
            });
    }
}

/// 筛选时把匹配的节点和它的后代平铺成列表，路径里含 `needle` 的才收。
/// 根节点本身是指针时展开 1 跳 `->` 成员；子节点是指针时只列出指针本身、不再向下递归，
/// 防止自引用指针链无限循环。数组只搜前 [`MAX_ARRAY_ROWS`] 个元素。
#[allow(clippy::too_many_arguments)]
fn collect_matches(
    syms: &SymbolTable,
    path: &str,
    ty: &NodeTy,
    cur_offset: Option<u64>,
    via_pointer: bool,
    needle: &str,
    depth: usize,
    out: &mut Vec<MatchRow>,
    clipped: &mut bool,
) {
    if out.len() >= MAX_MATCHES || depth >= MAX_DEPTH {
        return;
    }
    if let NodeTy::Arr { dims, .. } = ty {
        if dims
            .first()
            .copied()
            .flatten()
            .is_some_and(|n| n > MAX_ARRAY_ROWS)
        {
            *clipped = true;
        }
    }
    let is_ptr = is_pointer_node(syms, ty);
    let recurse_children = !is_ptr || depth == 0;
    let children = if recurse_children {
        node_children(syms, ty)
    } else {
        Vec::new()
    };
    let is_leaf = children.is_empty();
    if path.to_lowercase().contains(needle) {
        out.push(MatchRow {
            path: path.to_string(),
            tyname: node_name(syms, ty),
            leaf: is_leaf,
            is_pointer: is_ptr,
            offset: (depth > 0).then_some(cur_offset).flatten(),
            via_pointer,
        });
        if out.len() >= MAX_MATCHES {
            return;
        }
    }
    for child in children {
        if child.bit_field {
            continue;
        }
        let next_offset = if child.via_pointer {
            child.offset
        } else {
            cur_offset
                .zip(child.offset)
                .map(|(b, o)| b.saturating_add(o))
        };
        collect_matches(
            syms,
            &format!("{path}{}", child.suffix),
            &child.ty,
            next_offset,
            via_pointer || child.via_pointer,
            needle,
            depth + 1,
            out,
            clipped,
        );
    }
}

impl App {
    /// 成员树窗口：展开结构体、类、数组和指向结构体的指针，支持勾选批量添加并指定目标图。
    pub(crate) fn ui_tree(&mut self, ctx: &egui::Context) {
        let Some(mut tree) = self.tree.take() else {
            return;
        };
        let editable = !self.sampling && !self.starting;
        let existing: HashSet<String> =
            self.watches.iter().map(|w| w.target.name.clone()).collect();
        let existing_refs: HashSet<&str> = existing.iter().map(String::as_str).collect();
        let mut open = tree.open;
        let mut add_one: Option<String> = None;
        let mut add_batch: Option<Vec<String>> = None;
        let fold = egui::Id::new("var_tree_collapsed");
        let mut collapsed = ctx
            .data_mut(|d| d.get_persisted::<bool>(fold))
            .unwrap_or(false);
        let root_node = node_ty(&self.syms, tree.ty);
        let root_is_ptr = is_pointer_node(&self.syms, &root_node);
        let default_w = (ctx.content_rect().width() - 32.0).clamp(420.0, 580.0);
        let default_h = (ctx.content_rect().height() - 64.0).clamp(360.0, 520.0);
        egui::Window::new(tr("Members", "成员"))
            .id(egui::Id::new("var_tree"))
            .title_bar(false)
            .frame(theme::floating_frame(ctx))
            .default_width(default_w)
            .default_height(default_h)
            .max_height(ctx.content_rect().height() - 48.0)
            .resizable(!collapsed)
            .show(ctx, |ui| {
                theme::floating_header(
                    ui,
                    "XRDAP / ELF / TREE",
                    tr("Members", "成员"),
                    &mut collapsed,
                    &mut open,
                );
                if collapsed {
                    return;
                }
                let ptr_hint = if root_is_ptr {
                    tr("  (pointer, expands via ->)", "  （指针，按 -> 展开）")
                } else {
                    ""
                };
                let head = format!(
                    "0x{:08X}  {}{}",
                    tree.addr,
                    self.syms.name_of(tree.ty),
                    ptr_hint
                );
                ui.add(egui::Label::new(RichText::new(head).weak().small()).truncate());
                ui.horizontal(|ui| {
                    let clear_w = if tree.filter.is_empty() { 0.0 } else { 28.0 };
                    let w = (ui.available_width() - clear_w - 8.0).max(60.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut tree.filter)
                            .hint_text(tr(
                                "Filter: members whose path contains this text, e.g. pid",
                                "筛选：路径里含这段文字的成员，例如 pid",
                            ))
                            .desired_width(w),
                    );
                    if !tree.filter.is_empty()
                        && ui
                            .button("×")
                            .on_hover_text(tr("Clear filter", "清空筛选"))
                            .clicked()
                    {
                        tree.filter.clear();
                    }
                });
                let needle = tree.filter.trim().to_lowercase();
                if !needle.is_empty() && tree.matches.as_ref().is_none_or(|m| m.needle != needle) {
                    let mut rows = Vec::new();
                    let mut clipped = false;
                    collect_matches(
                        &self.syms,
                        &tree.path,
                        &root_node,
                        Some(0),
                        false,
                        &needle,
                        0,
                        &mut rows,
                        &mut clipped,
                    );
                    tree.matches = Some(TreeMatches {
                        needle: needle.clone(),
                        rows,
                        clipped,
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(trf!("Selected: {}", "已选 {} 项", tree.selected.len()))
                            .small()
                            .strong(),
                    );
                    ui.label(RichText::new(tr("Chart", "图")).small());
                    ui.add(
                        egui::DragValue::new(&mut tree.chart)
                            .range(1..=MAX_CHARTS)
                            .speed(0.05),
                    )
                    .on_hover_text(tr(
                        "Chart number for newly added variables",
                        "新添加变量放入第几张图",
                    ));
                    ui.checkbox(&mut tree.plot, tr("Plot", "画曲线"))
                        .on_hover_text(tr(
                            "Enable curve plotting for newly added scalar variables",
                            "新添加的标量变量默认画曲线（指针本身仍默认不画）",
                        ));
                    let sel_n = tree.selected.len();
                    let add_label = trf!("Add selected ({sel_n})", "添加所选 ({sel_n})");
                    if ui
                        .add_enabled(editable && sel_n > 0, egui::Button::new(add_label))
                        .on_hover_text(tr(
                            "Add all checked variables to the watch table",
                            "将勾选的全部变量加入监视表",
                        ))
                        .clicked()
                    {
                        add_batch = Some(tree.selected.iter().cloned().collect());
                    }
                    if ui
                        .add_enabled(sel_n > 0, egui::Button::new(tr("Clear", "清空勾选")))
                        .clicked()
                    {
                        tree.selected.clear();
                    }
                    if !needle.is_empty() {
                        if let Some(m) = &tree.matches {
                            let selectable: Vec<String> = m
                                .rows
                                .iter()
                                .filter(|r| r.leaf || r.is_pointer)
                                .map(|r| r.path.clone())
                                .collect();
                            if ui
                                .add_enabled(
                                    editable && !selectable.is_empty(),
                                    egui::Button::new(tr("Select matches", "勾选匹配")),
                                )
                                .on_hover_text(tr(
                                    "Check all matching leaf and pointer rows",
                                    "勾选当前筛选结果中的全部叶子/指针项",
                                ))
                                .clicked()
                            {
                                for p in selectable {
                                    tree.selected.insert(p);
                                }
                            }
                        }
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("var_tree_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if needle.is_empty() {
                            let mut cx = TreeCtx {
                                syms: &self.syms,
                                existing: &existing_refs,
                                selected: &mut tree.selected,
                                editable,
                                add: None,
                                toggle_w: ui.spacing().icon_width + ui.spacing().item_spacing.x,
                            };
                            cx.node(
                                ui,
                                &tree.path,
                                &tree.path,
                                root_node.clone(),
                                NodePos {
                                    offset: Some(0),
                                    via_pointer: false,
                                    depth: 0,
                                },
                            );
                            add_one = cx.add;
                        } else {
                            let Some(m) = &tree.matches else { return };
                            if m.rows.is_empty() {
                                ui.label(
                                    RichText::new(tr("No matching members", "没有匹配的成员"))
                                        .weak(),
                                );
                            }
                            let truncated = m.rows.len() >= MAX_MATCHES;
                            for r in &m.rows {
                                let add_tip = if r.is_pointer {
                                    trf!(
                                        "Add pointer {} itself",
                                        "添加指针 {} 本身（地址）",
                                        r.path
                                    )
                                } else if r.leaf {
                                    trf!("Add {}", "添加 {}", r.path)
                                } else {
                                    trf!(
                                        "Add all members of {}",
                                        "添加 {} 的全部成员",
                                        r.path
                                    )
                                };
                                let off_text = format_offset(r.offset, r.via_pointer);
                                let hover = match (r.offset, r.via_pointer) {
                                    (Some(o), true) => format!(
                                        "{}  ({})  {} +0x{o:X}",
                                        r.path,
                                        r.tyname,
                                        tr("deref offset", "解引用偏移")
                                    ),
                                    (Some(o), false) => format!(
                                        "{}  ({})  {} +0x{o:X}",
                                        r.path,
                                        r.tyname,
                                        tr("offset", "偏移")
                                    ),
                                    (None, _) => format!("{}  ({})", r.path, r.tyname),
                                };
                                let can_select = editable && (r.leaf || r.is_pointer);
                                let checked = tree.selected.contains(&r.path);
                                let check_tip = if r.is_pointer {
                                    tr("Select pointer address itself", "勾选指针本身（地址）")
                                } else {
                                    tr("Select to batch add", "勾选以便批量添加")
                                };
                                let res = tree_row(
                                    ui,
                                    TreeRowParams {
                                        label: &r.path,
                                        hover: &hover,
                                        tyname: &r.tyname,
                                        offset_text: &off_text,
                                        already_added: existing_refs.contains(r.path.as_str()),
                                        add_tip: editable.then_some(add_tip.as_str()),
                                        check: can_select.then_some((checked, false, check_tip)),
                                        label_toggles: can_select,
                                    },
                                );
                                if res.add_clicked {
                                    add_one = Some(r.path.clone());
                                }
                                if res.check_toggled {
                                    if checked {
                                        tree.selected.remove(&r.path);
                                    } else {
                                        tree.selected.insert(r.path.clone());
                                    }
                                }
                            }
                            if truncated {
                                ui.label(
                                    RichText::new(trf!(
                                        "Only the first {MAX_MATCHES} matches are listed; narrow the filter",
                                        "只列出前 {MAX_MATCHES} 项，缩小筛选范围"
                                    ))
                                    .weak()
                                    .small(),
                                );
                            }
                            if m.clipped {
                                ui.label(
                                    RichText::new(trf!(
                                        "Arrays over {MAX_ARRAY_ROWS} elements were searched in their first {MAX_ARRAY_ROWS} only",
                                        "超过 {MAX_ARRAY_ROWS} 个元素的数组只搜了前 {MAX_ARRAY_ROWS} 个"
                                    ))
                                    .weak()
                                    .small(),
                                );
                            }
                            ui.label(
                                RichText::new(tr(
                                    "Child pointers are not recursed during filtering; clear the filter to expand -> manually.",
                                    "筛选时不会递归展开子指针；清空筛选后可手动点箭头按 -> 展开。",
                                ))
                                .weak()
                                .small(),
                            );
                        }
                    });
            });
        ctx.data_mut(|d| d.insert_persisted(fold, collapsed));
        let chart = tree.chart.clamp(1, MAX_CHARTS);
        let plot = tree.plot;
        if add_one.is_some() || add_batch.is_some() {
            open = true;
        }
        if let Some(expr) = add_one {
            let _ = self.add_expr_status(&expr, 1, plot, chart, false);
            tree.selected.remove(&expr);
        }
        if let Some(exprs) = add_batch {
            let (added, skipped, failed) = self.add_expr_batch(&exprs, 1, plot, chart);
            let failed_set: HashSet<&str> = failed.iter().map(String::as_str).collect();
            tree.selected.retain(|p| failed_set.contains(p.as_str()));
            self.log(trf!(
                "Batch add to chart {chart}: added {added}, skipped {skipped}, failed {}",
                "批量添加到图 {chart}：新增 {added}，跳过已有 {skipped}，失败 {}",
                failed.len()
            ));
        }
        tree.open = open;
        if open {
            self.tree = Some(tree);
        }
    }

    /// 在后台读 ELF。采样时不读：监视项按新 ELF 重新解析后，正在采样的条目就对不上了。
    pub(crate) fn load_elf(&mut self) {
        if self.sampling || self.starting {
            self.log(
                tr(
                    "The ELF cannot be reloaded while sampling; stop sampling first",
                    "采样中不能重新读 ELF，先停止采样",
                )
                .into(),
            );
            return;
        }
        if self.elf_loading.is_some() {
            return;
        }
        let path = PathBuf::from(self.elf_path.trim());
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let loaded = xrdap::elf::load(&path)
                .map(|syms| {
                    let vars = var_rows(&syms);
                    (syms, vars)
                })
                .map_err(|e| e.to_string());
            let _ = tx.send((path, loaded));
            ctx.request_repaint();
        });
        self.elf_loading = Some(rx);
    }

    /// 后台读完 ELF 时换上新的符号表，已有的监视项按名字重新解析。
    pub(crate) fn poll_elf(&mut self) {
        let Some(rx) = &self.elf_loading else {
            return;
        };
        let Ok((path, loaded)) = rx.try_recv() else {
            return;
        };
        self.elf_loading = None;
        let mut keep: Vec<SavedWatch> =
            self.watches.drain(..).map(|w| SavedWatch::of(&w)).collect();
        keep.append(&mut self.restore);
        match loaded {
            Ok((syms, vars)) => {
                self.log(trf!(
                    "Loaded {}: {} variables",
                    "读入 {}：{} 个变量",
                    path.display(),
                    vars.len()
                ));
                self.syms = syms;
                self.vars = vars;
                // 类型编号跟着旧符号表，换 ELF 后不能再拿它展开
                self.tree = None;
            }
            Err(e) => self.log(trf!("Loading the ELF failed: {e}", "读 ELF 失败：{e}")),
        }
        // 地址和类型以新 ELF 为准
        for w in keep {
            self.add_expr(&w.name, w.div, w.show, w.chart, true);
        }
    }

    /// 解析表达式并加进监视表。结构体、数组展开成各个成员；已有同名项时跳过。
    pub(crate) fn add_expr(&mut self, text: &str, div: u16, show: bool, chart: u8, quiet: bool) {
        let _ = self.add_expr_status(text, div, show, chart, quiet);
    }

    /// 批量添加表达式，返回 `(新增数量, 跳过已有数量, 失败表达式列表)`。
    pub(crate) fn add_expr_batch(
        &mut self,
        exprs: &[String],
        div: u16,
        show: bool,
        chart: u8,
    ) -> (usize, usize, Vec<String>) {
        let mut added_total = 0;
        let mut skipped_total = 0;
        let mut failed = Vec::new();
        for expr in exprs {
            match self.add_expr_status(expr, div, show, chart, true) {
                Ok(0) => skipped_total += 1,
                Ok(n) => added_total += n,
                Err(()) => failed.push(expr.clone()),
            }
        }
        (added_total, skipped_total, failed)
    }

    /// 解析表达式并加进监视表；返回 `Ok(新增数量)`，或 `Err(())`（出错时已记录日志）。
    fn add_expr_status(
        &mut self,
        text: &str,
        div: u16,
        show: bool,
        chart: u8,
        quiet: bool,
    ) -> Result<usize, ()> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(0);
        }
        let mut r = Resolver::new(&mut self.syms);
        let res = r.resolve_all(text);
        let notes = std::mem::take(&mut r.notes);
        for n in notes {
            self.log(trf!("Note: {n}", "提示：{n}"));
        }
        match res {
            Ok(targets) => {
                let mut added = 0;
                for t in targets {
                    if self.watches.iter().any(|w| w.target.name == t.name) {
                        continue;
                    }
                    let id = self.next_id;
                    self.next_id += 1;
                    // 新加的指针默认不画曲线；恢复的监视项按保存的设置
                    let show = show && (quiet || !matches!(t.ty.kind, ScalarKind::Pointer));
                    self.watches.push(Watch {
                        id,
                        target: t,
                        div: div.max(1),
                        show,
                        latest: None,
                        failed: false,
                        write_text: String::new(),
                        note: String::new(),
                        series: Series::new(KEEP_S, MAX_POINTS),
                        channel: id as usize,
                        chart: chart.clamp(1, MAX_CHARTS),
                        changed_at: None,
                    });
                    added += 1;
                }
                if !quiet && added == 0 {
                    self.log(trf!(
                        "{text} is already in the watch table",
                        "{text} 已经在监视表里"
                    ));
                }
                Ok(added)
            }
            Err(e) => {
                self.log(trf!("{text}: {e}", "{text}：{e}"));
                Err(())
            }
        }
    }

    pub(crate) fn ui_elf(&mut self, ui: &mut egui::Ui) {
        theme::section(ui, "XRDAP / ELF", "ELF");
        let mut load = false;
        // 从右往左排：先放按钮，输入框占剩下的宽度，不会把面板越撑越宽
        // 采样时不能换 ELF，读的过程中也不能再读
        let idle = !self.sampling && !self.starting && self.elf_loading.is_none();
        right_to_left_row(ui, |ui| {
            if self.elf_loading.is_some() {
                ui.add(egui::Spinner::new());
            }
            load |= ui
                .add_enabled(idle, egui::Button::new(tr("Reload", "重新读")))
                .on_disabled_hover_text(tr(
                    "The ELF cannot be reloaded while sampling",
                    "采样中不能重新读 ELF",
                ))
                .clicked();
            if ui
                .add_enabled(idle, egui::Button::new("…"))
                .on_hover_text(tr("Choose a file", "选择文件"))
                .clicked()
            {
                let mut d = rfd::FileDialog::new()
                    .add_filter("ELF", &["elf", "axf", "out"])
                    .add_filter(tr("All files", "所有文件"), &["*"]);
                if let Some(dir) = Path::new(self.elf_path.trim())
                    .parent()
                    .filter(|p| p.is_dir())
                {
                    d = d.set_directory(dir);
                }
                if let Some(p) = d.pick_file() {
                    self.elf_path = p.display().to_string();
                    load = true;
                }
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.elf_path)
                    .hint_text(tr("ELF built with -g", "带 -g 调试信息的 ELF"))
                    .desired_width(fill_width(ui)),
            );
        });
        if load {
            self.load_elf();
        }
    }

    pub(crate) fn ui_vars(&mut self, ui: &mut egui::Ui) {
        theme::section(ui, "XRDAP / ELF / VARS", tr("Add variables", "添加变量"));
        let editable = !self.sampling && !self.starting;
        let mut add: Option<String> = None;
        let mut open_tree: Option<(String, u64, TypeId)> = None;
        ui.add_enabled_ui(editable, |ui| {
            right_to_left_row(ui, |ui| {
                let clicked = ui.button(tr("Add", "添加")).clicked();
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.expr)
                        .hint_text(tr(
                            "Expression, e.g. motor[1].pid->out",
                            "表达式，例如 motor[1].pid->out",
                        ))
                        .desired_width(fill_width(ui)),
                );
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if clicked || enter {
                    add = Some(std::mem::take(&mut self.expr));
                }
            });
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text(trf!(
                        "Search {} variables",
                        "在 {} 个变量里搜索",
                        self.vars.len()
                    ))
                    .desired_width(fill_width(ui)),
            );
            ui.checkbox(
                &mut self.user_only,
                tr("Own variables only", "只看自己的变量"),
            )
            .on_hover_text(tr(
                "Hides variables of HAL, CMSIS, RTOS, middleware and the C library (guessed from the source file path)",
                "隐藏 HAL、CMSIS、RTOS、中间件和 C 库里的变量（按源文件路径猜测）",
            ));
            let needle = self.search.trim().to_lowercase();
            let user_only = self.user_only;
            let hits: Vec<usize> = self
                .vars
                .iter()
                .enumerate()
                .filter(|(_, v)| !(user_only && v.system))
                .filter(|(_, v)| needle.is_empty() || v.lower.contains(&needle))
                .map(|(i, _)| i)
                .collect();
            let row_h = ui.spacing().interact_size.y;
            let add_w = 46.0;
            let tree_w = 52.0;
            // 左栏在滚动区里，可用高度没有上限：列表取左栏剩下的可见高度，至少 200
            let (top, view_h) = self.left_view;
            let list_h = (view_h - (ui.cursor().top() - top) - 28.0).max(200.0);
            egui::ScrollArea::vertical()
                .id_salt("vars")
                .min_scrolled_height(list_h)
                .max_height(list_h)
                .auto_shrink([false, false])
                .show_rows(ui, row_h, hits.len(), |ui, range| {
                    for &i in &hits[range] {
                        let v = &self.vars[i];
                        let row_w = ui.available_width();
                        ui.allocate_ui_with_layout(
                            egui::vec2(row_w, row_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if ui
                                    .add_sized(
                                        egui::vec2(add_w, (row_h - 4.0).max(20.0)),
                                        egui::Button::new(tr("Add", "添加")).small(),
                                    )
                                    .clicked()
                                {
                                    add = Some(xrdap::expr::name_expr(&v.name));
                                }
                                if v.expandable {
                                    let btn_text = if v.is_pointer {
                                        tr("Ptr→", "成员→")
                                    } else {
                                        tr("Tree", "成员")
                                    };
                                    let tip = if v.is_pointer {
                                        tr(
                                            "Open pointer member tree (->)",
                                            "打开指针成员树（按 -> 展开）",
                                        )
                                    } else {
                                        tr("Open the member tree", "打开成员树")
                                    };
                                    if ui
                                        .add_sized(
                                            egui::vec2(tree_w, (row_h - 4.0).max(20.0)),
                                            egui::Button::new(RichText::new(btn_text).small()),
                                        )
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        open_tree = Some((
                                            xrdap::expr::name_expr(&v.name),
                                            v.addr,
                                            v.ty_id,
                                        ));
                                    }
                                } else {
                                    ui.allocate_space(egui::vec2(tree_w, (row_h - 4.0).max(20.0)));
                                }
                                let size = v
                                    .size
                                    .map(|s| format!("{s} B"))
                                    .unwrap_or_else(|| "?".into());
                                let kind = if v.system {
                                    tr(", third-party code", "，第三方代码")
                                } else {
                                    ""
                                };
                                let ptr_hint = if v.is_pointer && v.expandable {
                                    tr("\nDouble-click to open member tree (->)", "\n双击打开指针成员树（->）")
                                } else if v.expandable {
                                    tr("\nDouble-click to open member tree", "\n双击打开成员树")
                                } else {
                                    ""
                                };
                                let mut job = egui::text::LayoutJob::default();
                                job.append(
                                    &format!("{}  ", v.name),
                                    0.0,
                                    egui::TextFormat {
                                        font_id: egui::TextStyle::Body.resolve(ui.style()),
                                        color: ui.visuals().text_color(),
                                        ..Default::default()
                                    },
                                );
                                job.append(
                                    &v.ty,
                                    0.0,
                                    egui::TextFormat {
                                        font_id: egui::TextStyle::Small.resolve(ui.style()),
                                        color: ui.visuals().weak_text_color(),
                                        ..Default::default()
                                    },
                                );
                                let lbl = ui
                                    .add(
                                        egui::Label::new(job)
                                            .truncate()
                                            .selectable(false)
                                            .sense(if v.expandable {
                                                egui::Sense::click()
                                            } else {
                                                egui::Sense::hover()
                                            }),
                                    )
                                    .on_hover_text(format!(
                                        "{}\n0x{:08X}  {}  {size}{kind}{ptr_hint}",
                                        v.name, v.addr, v.ty
                                    ));
                                if v.expandable && lbl.double_clicked() {
                                    open_tree = Some((
                                        xrdap::expr::name_expr(&v.name),
                                        v.addr,
                                        v.ty_id,
                                    ));
                                }
                            },
                        );
                    }
                });
        });
        if let Some((path, addr, ty)) = open_tree {
            self.tree = Some(VarTree::new(path, addr, ty));
        }
        if let Some(name) = add {
            self.add_expr(&name, 1, true, 1, false);
        }
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> SymbolTable {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../xrdap/tests/fixtures")
            .join(name);
        xrdap::elf::load(&p).unwrap()
    }

    /// 数组按维度展开成 [0]、[1]，结构体成员用 .名字。
    #[test]
    fn children_of_array_and_struct() {
        let syms = fixture("types.elf");
        let v = &syms.vars["motor"][0];
        let root = node_ty(&syms, v.ty);
        let kids = node_children(&syms, &root);
        assert_eq!(kids.len(), 2);
        assert_eq!(kids[0].suffix, "[0]");
        assert_eq!(kids[1].suffix, "[1]");
        let members = node_children(&syms, &kids[0].ty);
        assert!(members.iter().any(|c| c.suffix == ".current"));
        assert!(members.iter().any(|c| c.suffix == ".pid"));
    }

    /// 筛选收的是完整路径，能按成员名找到深层节点。
    #[test]
    fn collect_matches_by_member_name() {
        let syms = fixture("types.elf");
        let v = &syms.vars["motor"][0];
        let root = node_ty(&syms, v.ty);
        let mut rows = Vec::new();
        let mut clipped = false;
        collect_matches(
            &syms,
            "motor",
            &root,
            Some(0),
            false,
            "pid",
            0,
            &mut rows,
            &mut clipped,
        );
        assert!(!clipped);
        assert!(rows.iter().any(|r| r.path == "motor[1].pid"));
        assert!(rows.iter().all(|r| r.path.to_lowercase().contains("pid")));
    }

    /// 变量的类型在它的编译单元里只有声明时，换成别的编译单元里的完整定义展开，和读写时一样。
    #[test]
    fn declaration_only_type_expands() {
        let mut syms = fixture("decl.elf");
        let v = &syms.vars["port"][0];
        let root = node_ty(&syms, v.ty);
        let kids: Vec<String> = node_children(&syms, &root)
            .into_iter()
            .map(|c| c.suffix)
            .collect();
        assert_eq!(kids, [".rx", ".tx", ".buf"]);
        let mut rows = Vec::new();
        let mut clipped = false;
        collect_matches(
            &syms,
            "port",
            &root,
            Some(0),
            false,
            "buf",
            0,
            &mut rows,
            &mut clipped,
        );
        assert!(rows.iter().any(|r| r.path == "port.buf[3]"), "{rows:?}");
        for r in &rows {
            xrdap::expr::Resolver::new(&mut syms)
                .resolve_all(&r.path)
                .unwrap_or_else(|e| panic!("{}: {e}", r.path));
        }
    }

    /// 超过展开上限的数组在筛选时只搜前面的元素，并且说明。
    #[test]
    fn long_array_is_clipped() {
        let syms = fixture("types.elf");
        let long = NodeTy::Arr {
            elem: syms.vars["motor"][0].ty,
            dims: vec![Some(MAX_ARRAY_ROWS + 1)],
        };
        let mut rows = Vec::new();
        let mut clipped = false;
        collect_matches(
            &syms,
            "x",
            &long,
            Some(0),
            false,
            "zzz",
            0,
            &mut rows,
            &mut clipped,
        );
        assert!(clipped && rows.is_empty());
    }

    /// 函数作用域的 static 也能从根变量展开，路径带函数名。
    #[test]
    fn tree_of_function_static() {
        let syms = fixture("statics.elf");
        let v = &syms.vars["statics_touch::func_static"][0];
        let root = node_ty(&syms, v.ty);
        assert!(node_children(&syms, &root).is_empty());
    }

    /// 指针指向结构体/类时按 `->` 展开；自引用指针在筛选与全选时不会无限递归。
    #[test]
    fn pointer_expands_via_arrow_without_cycles() {
        use xrdap::types::{Aggregate, Encoding, Variable};

        let mut syms = SymbolTable::new();
        let f32_ty = syms.add(Type::Base {
            name: "float".into(),
            size: 4,
            enc: Encoding::Float,
        });
        let node_ty_id = syms.add(Type::Void);
        let ptr_ty = syms.add(Type::Pointer {
            target: Some(node_ty_id),
            size: 4,
        });
        syms.types[node_ty_id] = Type::Struct {
            kind: Aggregate::Class,
            name: Some("Node".into()),
            size: Some(8),
            members: vec![
                Member {
                    name: Some("value".into()),
                    offset: 0,
                    ty: f32_ty,
                    bit_size: None,
                },
                Member {
                    name: Some("next".into()),
                    offset: 4,
                    ty: ptr_ty,
                    bit_size: None,
                },
            ],
            declaration: false,
        };
        syms.vars.insert(
            "head".into(),
            vec![Variable {
                name: "head".into(),
                addr: 0x2000_0000,
                ty: ptr_ty,
                unit: "user/app.cpp".into(),
            }],
        );
        let root = node_ty(&syms, ptr_ty);
        let kids = node_children(&syms, &root);
        assert_eq!(
            kids.iter()
                .map(|c| (c.suffix.as_str(), c.via_pointer, c.offset))
                .collect::<Vec<_>>(),
            vec![("->value", true, Some(0)), ("->next", true, Some(4))]
        );

        let mut rows = Vec::new();
        let mut clipped = false;
        collect_matches(
            &syms,
            "head",
            &root,
            Some(0),
            false,
            "",
            0,
            &mut rows,
            &mut clipped,
        );
        assert!(rows
            .iter()
            .any(|r| r.path == "head->value" && r.via_pointer));
        assert!(rows.iter().any(|r| r.path == "head->next" && r.is_pointer));
        assert!(!rows.iter().any(|r| r.path.contains("next->")));

        let mut leaves = Vec::new();
        let _ = collect_selectable_leaves(&syms, "head", &root, true, 0, &mut leaves);
        assert_eq!(leaves, vec!["head->value", "head->next"]);

        for expr in &leaves {
            xrdap::expr::Resolver::new(&mut syms)
                .resolve_all(expr)
                .unwrap_or_else(|e| panic!("{expr}: {e}"));
        }
    }

    /// 批量添加时遵守目标图编号和画曲线开关，并对已有项去重。
    #[test]
    fn batch_add_respects_chart_and_plot_flags() {
        let mut a = App::with_settings(egui::Context::default(), "127.0.0.1:0", |_| None);
        a.syms = fixture("types.elf");
        a.add_expr("motor[0].current", 1, true, 1, false);
        let exprs = vec![
            "motor[0].current".to_string(),
            "motor[1].current".to_string(),
            "motor[1].pid".to_string(),
        ];
        let (added, skipped, failed) = a.add_expr_batch(&exprs, 1, false, 3);
        assert_eq!(added, 2);
        assert_eq!(skipped, 1);
        assert!(failed.is_empty());
        let w1 = a
            .watches
            .iter()
            .find(|w| w.target.name == "motor[1].current")
            .unwrap();
        assert!(!w1.show);
        assert_eq!(w1.chart, 3);
        let w0 = a
            .watches
            .iter()
            .find(|w| w.target.name == "motor[0].current")
            .unwrap();
        assert!(w0.show);
        assert_eq!(w0.chart, 1);
    }

    /// 基类/匿名结构体偏移在成员树中正确累加。
    #[test]
    fn base_class_offset_accumulates() {
        use xrdap::types::{Aggregate, Encoding};

        let mut syms = SymbolTable::new();
        let u32_ty = syms.add(Type::Base {
            name: "uint32_t".into(),
            size: 4,
            enc: Encoding::Unsigned,
        });
        let base_ty = syms.add(Type::Struct {
            kind: Aggregate::Class,
            name: Some("Base".into()),
            size: Some(4),
            members: vec![Member {
                name: Some("id".into()),
                offset: 0,
                ty: u32_ty,
                bit_size: None,
            }],
            declaration: false,
        });
        let derived_ty = syms.add(Type::Struct {
            kind: Aggregate::Class,
            name: Some("Derived".into()),
            size: Some(12),
            members: vec![
                Member {
                    name: None,
                    offset: 4,
                    ty: base_ty,
                    bit_size: None,
                },
                Member {
                    name: Some("val".into()),
                    offset: 8,
                    ty: u32_ty,
                    bit_size: None,
                },
            ],
            declaration: false,
        });
        let kids = node_children(&syms, &node_ty(&syms, derived_ty));
        assert_eq!(
            kids.iter()
                .map(|c| (c.suffix.as_str(), c.offset))
                .collect::<Vec<_>>(),
            vec![(".id", Some(4)), (".val", Some(8))]
        );
    }
}
