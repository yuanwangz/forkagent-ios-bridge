//! 元素树解析（纯函数）。行为与 toolkit 的 `src/iphone_mcp/elements.py` 一致：
//!
//! - 只保留有 label/name/value 的元素
//! - 按坐标判断是否在屏幕内（请求时排除了 WDA 的可见性计算：完整树 7～8 秒，排除后约 0.3 秒）
//! - 铺满全屏的 Application/Window 之类去掉；父子重复（同文字同位置）去重
//! - 按钮、单元格里重复按钮文字的子文字、按钮里的图标、滚动条、状态栏、只有开发者标识的容器和图片去掉
//!   （只占 token，按名字点按钮本身就行）
//! - 小组件里的元素 WDA 给的是相对小组件的坐标，换算成屏幕坐标
//! - 点击中心取元素在屏幕内的部分；中心被后面（上层）的东西盖住时另找没被盖住的点（[`Tree::tap_point`]）
//! - 锁屏密码键盘的 `Key` 元素不显示时也在树里，**不能**据此判断键盘已出现
//!
//! 屏幕尺寸和方向（[`ScreenSize`]、[`Rotation`]）也在这里：解析要用，HID 和画面也用。
//!
//! 读到的树先是 [`Source`]（[`Node`] 组成的原样的树：WDA 的 `/source` 从 XML 读来，原生控制由无障碍元素直接拼成），
//! 再由 [`Tree::of`] 算出留下哪些元素、在哪、谁盖住谁。
//!
//! 分在几个文件里：`geometry`（矩形、方向、坐标换算）、`node`（读写 XML）、`parse`（从节点算出 [`Tree`]）、`query`（在树里找、点哪里）、`lock`（锁屏的
//! 键盘、密码栏、封面）。类型都在这里，各文件里是它们的实现

mod geometry;
mod lock;
mod node;
mod parse;
mod query;
#[cfg(test)]
mod tests;

pub use lock::{
    CoverSheet, cover_sheet, delete_key, keypad, parse_passcode_value, passcode_field, use_passcode_button,
};
pub use parse::{parse, parse_tree};
pub use query::{MatchMode, Selector, field_values, filter, find, find_matching, find_shown, find_shown_matching};

use std::sync::LazyLock;

use regex::Regex;

/// The patterns are compile-time constants, only checked by the tests that use them
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// `/source?format=xml&excluded_attributes=` 要排除的属性
pub const SOURCE_EXCLUDED: &str =
    "visible,accessible,focused,enabled,selected,index,traits,placeholderValue,hittable,customActions,nativeFrame";

/// 元素树里的一个节点，读到时的样子：类型、文字和元素树里的坐标，还没算在不在屏幕上、谁盖住谁（[`Tree::of`]）。
/// 文字已去掉首尾空白
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Node {
    /// 不带 `XCUIElementType`：`Button`、`StaticText`…
    pub kind: String,
    pub label: String,
    pub name: String,
    pub value: String,
    pub selected: bool,
    pub disabled: bool,
    pub focused: bool,
    /// 元素树坐标：小组件里的相对小组件，iPad 横屏时 SpringBoard 的是竖屏坐标
    pub frame: Rect,
    pub children: Vec<Node>,
}

/// 读到的一棵树：根（一般只有 Application 一个），和读没读完。没读完（XML 断了、出错）时，没找到的东西不能当成没有
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Source {
    pub roots: Vec<Node>,
    pub incomplete: bool,
    /// Root Application `processId` when reported by WDA `/source` XML
    pub app_pid: Option<i64>,
    /// Root Application `bundleId` when reported by WDA `/source` XML
    pub app_bundle: Option<String>,
}

/// 屏幕坐标下的矩形（点）
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 屏幕逻辑尺寸（点）
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ScreenSize {
    pub width: f64,
    pub height: f64,
}

/// 界面相对设备竖放转了多少（WDA `GET /rotation` 的 z；`/orientation`、SpringBoard 报的方向也换成它）。HID 触摸始终按设备竖放的坐标解释，
/// 横屏时要把界面上的点换算回去。真机：iPhone 15 Pro Max 摄像头在左 z=270、在右 z=90；
/// iPad mini 5 Home 键在左 z=90。两个横屏方向 WDA 的 `/orientation` 都报 `LANDSCAPE`，分不出来
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    Portrait,
    /// z=90：竖放的顶边转到了屏幕右边（iPad：Home 键在左）
    TopToRight,
    /// z=180
    UpsideDown,
    /// z=270：竖放的顶边转到了屏幕左边（iPad：Home 键在右）
    TopToLeft,
}

/// 解析元素树要知道的：当前方向下的屏幕尺寸，和方向（不知道时为 None，不做坐标换算）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub screen: ScreenSize,
    pub rotation: Option<Rotation>,
}

#[derive(Debug, Clone, Default)]
pub struct Element {
    pub kind: String,
    pub label: String,
    pub name: String,
    pub value: String,
    pub selected: bool,
    pub disabled: bool,
    pub focused: bool,
    pub center: (i64, i64),
    pub size: (i64, i64),
    /// 在屏幕内的部分（屏幕坐标）
    pub visible: Rect,
    /// 在整棵树里的先后序号：(自己, 最后一个后代)。后出现的画在上层
    span: (usize, usize),
    /// 在哪一层，判断谁能盖住它（见 [`Tree::tap_point`]）
    layer: Layer,
    /// 最近的栏、键盘、弹窗、面板祖先（含自己）的序号；0 = 没有。同一个栏/弹窗里的东西互相不算盖住
    group: usize,
    /// 所在的可滚动区域（屏幕坐标）；不在可滚动内容里时为 None
    scroller: Option<Rect>,
}

/// 元素所在的层
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Layer {
    /// 普通界面
    #[default]
    Plain,
    /// 可滚动的内容里（列表、网页）
    Scroll,
    /// 导航栏、工具栏、标签栏里
    Bar,
}

/// 可能盖住别的元素的东西，包括没有文字的容器（例如悬浮搜索栏的底板、键盘）。
/// 可滚动内容里的节点不算（单元格的背景层、滚到导航栏底下的行）
#[derive(Debug, Clone)]
struct Blocker {
    span: (usize, usize),
    rect: Rect,
    /// 在工具栏、标签栏、键盘、弹窗、面板里（浮在内容上面的层）
    floating: bool,
    /// 在键盘、弹窗、面板里（能盖住导航栏的）
    modal: bool,
    /// 同 [`Element::group`]
    group: usize,
    /// 自己或第一个有文字的后代的文字，用来告诉调用方是什么挡着
    name: String,
}

/// Why a read of the element tree stopped before visiting every node
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteReason {
    /// Reached the element count limit
    ElementLimit,
    /// Reached the read time budget
    Timeout,
    /// Reached the maximum hierarchy depth
    DepthLimit,
    /// One or more live elements could not be read
    Unreadable,
    /// SpringBoard's overlay layer (alerts, banners) was not read in full
    OverlaysIncomplete,
}

impl IncompleteReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ElementLimit => "element_limit",
            Self::Timeout => "timeout",
            Self::DepthLimit => "depth_limit",
            Self::Unreadable => "unreadable",
            Self::OverlaysIncomplete => "overlays_incomplete",
        }
    }
}

/// 解析后的元素树
#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub elements: Vec<Element>,
    blockers: Vec<Blocker>,
    /// 屏幕上有转圈的加载指示（ActivityIndicator，有没有文字都算）
    pub loading: bool,
    /// Some nodes may not have been observed. Missing text on this tree does not prove absence.
    pub incomplete: bool,
    /// Why [`Self::incomplete`] was set, when known (for example native AX element limit or timeout)
    pub incomplete_reason: Option<IncompleteReason>,
    /// Oriented screen dimensions in points when this tree was parsed
    pub screen: Option<ScreenSize>,
    /// Foreground application PID when read natively via `remoteAXService` or from WDA `/source` XML
    pub app_pid: Option<i64>,
    /// Foreground application bundle identifier when reported by WDA `/source` XML
    pub app_bundle: Option<String>,
}

/// 按名字点击时实际点哪里
#[derive(Debug, Clone, PartialEq)]
pub enum TapPoint {
    Center((f64, f64)),
    /// 中心被 `by` 盖住，改点元素里没被盖住的 `at`
    Moved {
        at: (f64, f64),
        by: String,
    },
    /// 整个都被 `by` 盖住
    Covered {
        by: String,
    },
}
