pub mod args;
mod attr_edit_dialog;
mod endpoint_dialog;
mod focus_frame;
mod focus_gate;
mod method_dialog;
mod persist;

use std::fmt::Write as _;
use std::sync::Mutex;

use cursive::CbSink;
use cursive::Cursive;
use cursive::CursiveRunnable;
use cursive::direction::Orientation;
use cursive::event::{Event, EventResult, Key};
use cursive::style::{BaseColor, Color, ColorStyle, Effect, Effects, Style};
use cursive::theme::Theme;
use cursive::utils::markup::StyledString;
use cursive::view::{Nameable, Resizable, Scrollable, SizeConstraint};
use cursive::views::{
    BoxedView, Dialog, DummyView, EditView, LinearLayout, OnEventView, PaddedView, ResizedView,
    ScrollView, SelectView, TextView,
};
use opcua::types::NodeId;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use args::TuiArgs;
use focus_frame::FocusFrame;
use focus_gate::FocusGate;

use crate::engine::{Engine, FilePickTarget, FrontendCtx};
use crate::messages::{UiAction, UiUpdate};
use crate::model::{AppModel, ConnectionState, DetailTab};
use crate::types::LogLevel;

const ID_URL: &str = "url";
const ID_TITLE: &str = "title";
const ID_TREE: &str = "tree";
const ID_ATTRS: &str = "attrs";
const ID_REFS: &str = "refs";
const ID_SUBS: &str = "subs";
const ID_LOG: &str = "log";
const ID_CONNECT_BTN: &str = "connect_btn";
const ID_DISCONNECT_BTN: &str = "disconnect_btn";

const ID_URL_GATE: &str = "url_gate";
const ID_HISTORY_GATE: &str = "history_gate";
const ID_CONNECT_GATE: &str = "connect_gate";
const ID_DISCONNECT_GATE: &str = "disconnect_gate";
const ID_TREE_GATE: &str = "tree_gate";
const ID_ATTRS_GATE: &str = "attrs_gate";
const ID_REFS_GATE: &str = "refs_gate";
const ID_SUBS_GATE: &str = "subs_gate";

const ID_TREE_SIZE: &str = "tree_size";
const ID_ATTRS_SIZE: &str = "attrs_size";
const ID_SUBS_SIZE: &str = "subs_size";
const ID_LOG_SIZE: &str = "log_size";

const DEFAULT_TREE_WIDTH: usize = 36;
const DEFAULT_ATTRS_HEIGHT: usize = 12;
const DEFAULT_SUBS_HEIGHT: usize = 8;
const DEFAULT_LOG_HEIGHT: usize = 8;
const MIN_TREE_WIDTH: usize = 12;
const MAX_TREE_WIDTH: usize = 100;
const MIN_PANE_HEIGHT: usize = 3;
const MAX_PANE_HEIGHT: usize = 60;

const TITLE_HEIGHT: usize = 1;
const CONNECT_BAR_HEIGHT: usize = 3;
const FRAME_BORDER_HEIGHT: usize = 2;

pub fn run(
    mut engine: Engine,
    update_rx: mpsc::UnboundedReceiver<UiUpdate>,
    args: TuiArgs,
) -> anyhow::Result<()> {
    restore_persisted_state(&mut engine.model);
    apply_cli_overrides(&mut engine.model, &args);

    let (mut siv, ctx) = build_cursive(&engine.rt, update_rx);
    siv.set_user_data(TuiState::new(engine, ctx, args.path));

    bootstrap_session(&mut siv);
    siv.try_run()
        .map_err(|e| anyhow::anyhow!("terminal init failed: {e}"))?;
    save_state(&mut siv);
    final_disconnect(&mut siv);
    Ok(())
}

fn restore_persisted_state(model: &mut AppModel) {
    let saved = persist::load();
    if let Some(url) = saved.endpoint_url {
        model.endpoint_url = url;
    }
    if !saved.endpoint_history.is_empty() {
        model.endpoint_history = saved.endpoint_history;
    }
    restore_selection_paths(model, saved.last_selection_paths);
    restore_connection_prefs(model, saved.last_connection_selections);
    model.apply_saved_connection_prefs();
}

fn restore_selection_paths(
    model: &mut AppModel,
    raw: std::collections::HashMap<String, Vec<String>>,
) {
    use std::str::FromStr;
    for (url, ids) in raw {
        let path: Vec<NodeId> = ids
            .iter()
            .filter_map(|s| NodeId::from_str(s).ok())
            .collect();
        if !path.is_empty() {
            model.last_selection_paths.insert(url, path);
        }
    }
}

fn restore_connection_prefs(
    model: &mut AppModel,
    raw: std::collections::HashMap<String, persist::ConnectionSelection>,
) {
    for (url, sel) in raw {
        model.last_connection_selections.insert(url, sel.into());
    }
}

fn apply_cli_overrides(model: &mut AppModel, args: &TuiArgs) {
    if let Some(url) = args.url.as_ref() {
        model.endpoint_url = url.clone();
        model.apply_saved_connection_prefs();
    }
    if args.path.is_some() {
        model.last_selection_paths.remove(&model.endpoint_url);
    }
}

fn build_cursive(
    rt: &Runtime,
    update_rx: mpsc::UnboundedReceiver<UiUpdate>,
) -> (CursiveRunnable, CursiveCtx) {
    let mut siv = cursive::default();
    siv.set_theme(make_theme());
    let cb_sink = siv.cb_sink().clone();
    let ctx = CursiveCtx::new(cb_sink.clone());
    start_update_pump(rt, update_rx, cb_sink);
    build_ui(&mut siv);
    install_global_keys(&mut siv);
    (siv, ctx)
}

fn bootstrap_session(siv: &mut Cursive) {
    dispatch_action(siv, UiAction::TabSelected(DetailTab::References));
    refresh_all(siv);
    siv.focus_name(ID_CONNECT_BTN).ok();
}

fn save_state(siv: &mut Cursive) {
    let Some(st) = siv.user_data::<TuiState>() else {
        return;
    };
    let paths: std::collections::HashMap<String, Vec<String>> = st
        .engine
        .model
        .last_selection_paths
        .iter()
        .map(|(url, path)| (url.clone(), path.iter().map(|n| n.to_string()).collect()))
        .collect();
    let selections: std::collections::HashMap<String, persist::ConnectionSelection> = st
        .engine
        .model
        .last_connection_selections
        .iter()
        .map(|(url, prefs)| (url.clone(), prefs.into()))
        .collect();
    persist::save(&persist::SavedState {
        endpoint_url: Some(st.engine.model.endpoint_url.trim().to_string())
            .filter(|u| !u.is_empty()),
        endpoint_history: st.engine.model.endpoint_history.clone(),
        last_selection_paths: paths,
        last_connection_selections: selections,
    });
}

struct TuiState {
    engine: Engine,
    ctx: CursiveCtx,
    pending_quit: bool,
    last_connection: ConnectionState,
    last_applied_selection: Option<NodeId>,
    cli_path: Option<String>,
    dialog_open: bool,
    picker_loading: bool,
    unreachable_dialog_open: bool,
    method_dialog_open: bool,
    method_dialog_phase: Option<method_dialog::MethodPhase>,
    attr_edit_dialog_open: bool,
    attr_edit_dialog_phase: Option<attr_edit_dialog::AttrEditPhase>,
    tree_width: usize,
    attrs_height: usize,
    subs_height: usize,
    log_height: usize,
    sizes_initialized: bool,
}

impl TuiState {
    fn new(engine: Engine, ctx: CursiveCtx, cli_path: Option<String>) -> Self {
        Self {
            engine,
            ctx,
            cli_path,
            pending_quit: false,
            last_connection: ConnectionState::Disconnected,
            last_applied_selection: None,
            dialog_open: false,
            picker_loading: false,
            unreachable_dialog_open: false,
            method_dialog_open: false,
            method_dialog_phase: None,
            attr_edit_dialog_open: false,
            attr_edit_dialog_phase: None,
            tree_width: DEFAULT_TREE_WIDTH,
            attrs_height: DEFAULT_ATTRS_HEIGHT,
            subs_height: DEFAULT_SUBS_HEIGHT,
            log_height: DEFAULT_LOG_HEIGHT,
            sizes_initialized: false,
        }
    }
}

#[derive(Clone)]
struct CursiveCtx {
    cb_sink: CbSink,
    clipboard: std::sync::Arc<Mutex<Option<arboard::Clipboard>>>,
}

impl CursiveCtx {
    fn new(cb_sink: CbSink) -> Self {
        let clipboard = arboard::Clipboard::new().ok();
        if clipboard.is_none() {
            tracing::warn!("system clipboard unavailable; Copy path will only log");
        }
        Self {
            cb_sink,
            clipboard: std::sync::Arc::new(Mutex::new(clipboard)),
        }
    }
}

impl FrontendCtx for CursiveCtx {
    fn request_repaint(&self) {
        let _ = self.cb_sink.send(Box::new(|_siv: &mut Cursive| {}));
    }

    fn set_clipboard(&self, text: &str) {
        let Ok(mut guard) = self.clipboard.lock() else {
            return;
        };
        match guard.as_mut() {
            Some(cb) => {
                if let Err(e) = cb.set_text(text.to_owned()) {
                    tracing::warn!("clipboard write failed: {e}; text: {text}");
                }
            }
            None => tracing::info!("clipboard unavailable; text: {text}"),
        }
    }

    fn pick_file(
        &self,
        _rt: &Runtime,
        _update_tx: &mpsc::UnboundedSender<UiUpdate>,
        _target: FilePickTarget,
        _title: &str,
        _default_dir: &str,
    ) {
        tracing::warn!("file picker not available in TUI; type the path directly");
    }
}

fn make_theme() -> Theme {
    let mut theme = Theme::terminal_default();
    use cursive::style::{PaletteColor::*, PaletteStyle};
    let palette = &mut theme.palette;
    palette[Highlight] = Color::Dark(BaseColor::Yellow);
    palette[HighlightInactive] = Color::Dark(BaseColor::Blue);
    palette[HighlightText] = Color::Dark(BaseColor::Black);
    palette[PaletteStyle::EditableText] = ColorStyle::secondary().into();
    palette[PaletteStyle::EditableTextCursor] = Style {
        color: ColorStyle::secondary(),
        effects: Effects::only(Effect::Reverse),
    };
    theme
}

fn start_update_pump(
    rt: &Runtime,
    mut update_rx: mpsc::UnboundedReceiver<UiUpdate>,
    cb_sink: CbSink,
) {
    rt.spawn(async move {
        while let Some(update) = update_rx.recv().await {
            let send_result = cb_sink.send(Box::new(move |siv: &mut Cursive| {
                apply_and_refresh(siv, update);
            }));
            if send_result.is_err() {
                break;
            }
        }
    });
}

enum RefreshScope {
    Log,
    Subscriptions,
    All,
}

fn refresh_scope(update: &UiUpdate) -> RefreshScope {
    match update {
        UiUpdate::Log(_) => RefreshScope::Log,
        UiUpdate::DataChange { .. } => RefreshScope::Subscriptions,
        _ => RefreshScope::All,
    }
}

fn apply_and_refresh(siv: &mut Cursive, update: UiUpdate) {
    let scope = refresh_scope(&update);
    siv.with_user_data(|st: &mut TuiState| {
        let ctx = st.ctx.clone();
        st.engine.apply_update(&ctx, update);
    });
    match scope {
        RefreshScope::Log => {
            if let Some(text) = siv
                .user_data::<TuiState>()
                .map(|st| build_log_text(&st.engine.model))
            {
                refresh_log(siv, &text);
            }
        }
        RefreshScope::Subscriptions => {
            if let Some(rows) = siv
                .user_data::<TuiState>()
                .map(|st| build_subs_rows(&st.engine.model))
            {
                refresh_subs(siv, &rows);
            }
        }
        RefreshScope::All => {
            refresh_all(siv);
            sync_dialog(siv);
        }
    }
    maybe_finish_quit(siv);
}

fn dispatch_action(siv: &mut Cursive, action: UiAction) {
    siv.with_user_data(|st: &mut TuiState| {
        let ctx = st.ctx.clone();
        st.engine.dispatch(&ctx, action);
    });
    refresh_all(siv);
    sync_dialog(siv);
}

fn sync_dialog(siv: &mut Cursive) {
    let Some(st) = siv.user_data::<TuiState>() else {
        return;
    };
    let endpoints = (st.engine.model.endpoints_dialog_open, st.dialog_open);
    let unreachable = (
        st.engine.model.endpoints_error.is_some(),
        st.unreachable_dialog_open,
    );
    let method = (st.engine.model.method_call.is_some(), st.method_dialog_open);
    let attr_edit = (
        st.engine.model.attr_edit.is_some(),
        st.attr_edit_dialog_open,
    );
    sync_one_dialog(
        siv,
        endpoints,
        endpoint_dialog::show,
        endpoint_dialog::close,
        endpoint_dialog::refresh,
    );
    sync_one_dialog(
        siv,
        unreachable,
        endpoint_dialog::show_unreachable,
        endpoint_dialog::close_unreachable,
        endpoint_dialog::refresh_unreachable,
    );
    sync_one_dialog(
        siv,
        method,
        method_dialog::show,
        method_dialog::close,
        method_dialog::refresh,
    );
    sync_one_dialog(
        siv,
        attr_edit,
        attr_edit_dialog::show,
        attr_edit_dialog::close,
        attr_edit_dialog::refresh,
    );
}

fn sync_one_dialog(
    siv: &mut Cursive,
    (want, have): (bool, bool),
    show: fn(&mut Cursive),
    close: fn(&mut Cursive),
    refresh: fn(&mut Cursive),
) {
    match (want, have) {
        (true, false) => show(siv),
        (false, true) => close(siv),
        (true, true) => refresh(siv),
        (false, false) => {}
    }
}

fn request_quit(siv: &mut Cursive) {
    let Some(st) = siv.user_data::<TuiState>() else {
        siv.quit();
        return;
    };
    if st.pending_quit {
        tracing::warn!("force-quit requested; bailing immediately");
        siv.quit();
        return;
    }
    let conn = st.engine.model.connection;
    match conn {
        ConnectionState::Disconnected => siv.quit(),
        ConnectionState::Connected
        | ConnectionState::Connecting
        | ConnectionState::Reconnecting => {
            tracing::info!("quit requested — disconnecting first (press again to force)");
            st.pending_quit = true;
            dispatch_action(siv, UiAction::DisconnectClicked);
        }
        ConnectionState::Disconnecting => {
            tracing::info!("already disconnecting; will quit when finished");
            st.pending_quit = true;
        }
    }
}

fn maybe_finish_quit(siv: &mut Cursive) {
    let Some(st) = siv.user_data::<TuiState>() else {
        return;
    };
    if st.pending_quit && matches!(st.engine.model.connection, ConnectionState::Disconnected) {
        siv.quit();
    }
}

fn final_disconnect(siv: &mut Cursive) {
    if let Some(st) = siv.user_data::<TuiState>()
        && matches!(
            st.engine.model.connection,
            ConnectionState::Connected
                | ConnectionState::Connecting
                | ConnectionState::Reconnecting
        )
    {
        let client = st.engine.client.clone();
        st.engine.rt.block_on(async move {
            let _ = client.disconnect().await;
        });
    }
}

fn build_ui(siv: &mut Cursive) {
    siv.set_window_title("ua-client-tui");
    siv.set_fps(0);

    let title = TextView::new("OPC UA Client: Disconnected")
        .center()
        .with_name(ID_TITLE);
    let connect_bar = build_connect_bar();
    let tree = build_tree_view();
    let attrs = build_attrs_view();
    let refs = build_refs_view();
    let subs = build_subs_view();
    let log = build_log_view();

    let attrs_sized = ResizedView::new(
        SizeConstraint::Full,
        SizeConstraint::Fixed(DEFAULT_ATTRS_HEIGHT),
        BoxedView::boxed(framed(attrs, "Attributes")),
    )
    .with_name(ID_ATTRS_SIZE);
    let attrs_gate = gated(attrs_sized, ID_ATTRS_GATE);
    let attrs_resizable = with_height_resize(attrs_gate);

    let refs_gate = gated(framed(refs, "References"), ID_REFS_GATE);
    let refs_resizable = with_height_resize(refs_gate).full_height();

    let subs_sized = ResizedView::new(
        SizeConstraint::Full,
        SizeConstraint::Fixed(DEFAULT_SUBS_HEIGHT),
        BoxedView::boxed(framed(subs, "Subscriptions")),
    )
    .with_name(ID_SUBS_SIZE);
    let subs_gate = gated(subs_sized, ID_SUBS_GATE);
    let subs_resizable = with_subs_resize(subs_gate);

    let detail_pane = LinearLayout::new(Orientation::Vertical)
        .child(attrs_resizable)
        .child(refs_resizable)
        .child(subs_resizable);

    let tree_sized = ResizedView::new(
        SizeConstraint::Fixed(DEFAULT_TREE_WIDTH),
        SizeConstraint::Full,
        BoxedView::boxed(framed(tree, "Address Space")),
    )
    .with_name(ID_TREE_SIZE);
    let tree_gate = gated(tree_sized, ID_TREE_GATE);
    let tree_resizable = with_width_resize(tree_gate);

    let center = LinearLayout::new(Orientation::Horizontal)
        .child(tree_resizable)
        .child(detail_pane.full_width());

    let log_sized = ResizedView::new(
        SizeConstraint::Full,
        SizeConstraint::Fixed(DEFAULT_LOG_HEIGHT),
        BoxedView::boxed(framed(log, "Log")),
    )
    .with_name(ID_LOG_SIZE);
    let log_resizable = with_log_resize(log_sized);

    let root = LinearLayout::new(Orientation::Vertical)
        .child(title)
        .child(connect_bar)
        .child(center.full_height())
        .child(log_resizable);

    siv.add_fullscreen_layer(root.full_screen());
}

fn with_width_resize<V: cursive::view::View + 'static>(view: V) -> OnEventView<V> {
    OnEventView::new(view)
        .on_pre_event(Event::Alt(Key::Left), |s| resize_tree(s, -2))
        .on_pre_event(Event::Alt(Key::Right), |s| resize_tree(s, 2))
}

fn with_height_resize<V: cursive::view::View + 'static>(view: V) -> OnEventView<V> {
    OnEventView::new(view)
        .on_pre_event(Event::Alt(Key::Up), |s| resize_attrs(s, -1))
        .on_pre_event(Event::Alt(Key::Down), |s| resize_attrs(s, 1))
}

fn with_log_resize<V: cursive::view::View + 'static>(view: V) -> OnEventView<V> {
    OnEventView::new(view)
        .on_pre_event(Event::Alt(Key::Up), |s| resize_log(s, 1))
        .on_pre_event(Event::Alt(Key::Down), |s| resize_log(s, -1))
}

fn with_subs_resize<V: cursive::view::View + 'static>(view: V) -> OnEventView<V> {
    OnEventView::new(view)
        .on_pre_event(Event::Alt(Key::Up), |s| resize_subs(s, -1))
        .on_pre_event(Event::Alt(Key::Down), |s| resize_subs(s, 1))
}

fn resize_subs(siv: &mut Cursive, delta: isize) {
    resize_pane(
        siv,
        |st| &mut st.subs_height,
        ID_SUBS_SIZE,
        Orientation::Vertical,
        delta,
    );
}

fn resize_tree(siv: &mut Cursive, delta: isize) {
    resize_pane(
        siv,
        |st| &mut st.tree_width,
        ID_TREE_SIZE,
        Orientation::Horizontal,
        delta,
    );
}

fn resize_attrs(siv: &mut Cursive, delta: isize) {
    resize_pane(
        siv,
        |st| &mut st.attrs_height,
        ID_ATTRS_SIZE,
        Orientation::Vertical,
        delta,
    );
}

fn resize_log(siv: &mut Cursive, delta: isize) {
    resize_pane(
        siv,
        |st| &mut st.log_height,
        ID_LOG_SIZE,
        Orientation::Vertical,
        delta,
    );
}

fn resize_pane(
    siv: &mut Cursive,
    size_of: fn(&mut TuiState) -> &mut usize,
    id: &str,
    orientation: Orientation,
    delta: isize,
) {
    let (min, max) = match orientation {
        Orientation::Horizontal => (MIN_TREE_WIDTH, MAX_TREE_WIDTH),
        Orientation::Vertical => (MIN_PANE_HEIGHT, MAX_PANE_HEIGHT),
    };
    let Some(size) = siv.user_data::<TuiState>().map(|st| {
        let slot = size_of(st);
        *slot = (*slot as isize + delta).clamp(min as isize, max as isize) as usize;
        *slot
    }) else {
        return;
    };
    siv.call_on_name(id, |v: &mut ResizedView<BoxedView>| match orientation {
        Orientation::Horizontal => v.set_width(SizeConstraint::Fixed(size)),
        Orientation::Vertical => v.set_height(SizeConstraint::Fixed(size)),
    });
}

fn maybe_init_sizes(siv: &mut Cursive) {
    let already = siv
        .user_data::<TuiState>()
        .map(|st| st.sizes_initialized)
        .unwrap_or(true);
    if already {
        return;
    }
    let screen_height = siv.screen_size().y;
    if screen_height == 0 {
        return;
    }
    let log_height = siv
        .user_data::<TuiState>()
        .map(|st| st.log_height)
        .unwrap_or(DEFAULT_LOG_HEIGHT);
    let log_pane = log_height + FRAME_BORDER_HEIGHT;
    let attrs_and_refs_borders = 2 * FRAME_BORDER_HEIGHT;
    let chrome = TITLE_HEIGHT + CONNECT_BAR_HEIGHT + log_pane + attrs_and_refs_borders;
    let central = (screen_height as isize - chrome as isize).max(MIN_PANE_HEIGHT as isize * 2);
    let attrs = (((central * 2) / 3) as usize).clamp(
        MIN_PANE_HEIGHT,
        (central as usize).saturating_sub(MIN_PANE_HEIGHT),
    );

    if let Some(st) = siv.user_data::<TuiState>() {
        st.attrs_height = attrs;
        st.sizes_initialized = true;
    }
    siv.call_on_name(ID_ATTRS_SIZE, |v: &mut ResizedView<BoxedView>| {
        v.set_height(SizeConstraint::Fixed(attrs));
    });
}

fn framed<V: cursive::view::View + 'static>(view: V, title: &str) -> FocusFrame<BoxedView> {
    FocusFrame::new(BoxedView::boxed(view), title)
}

fn gated<V: cursive::view::View + 'static>(
    view: V,
    name: &str,
) -> cursive::views::NamedView<FocusGate<BoxedView>> {
    FocusGate::new(BoxedView::boxed(view)).with_name(name)
}

fn build_connect_bar() -> impl cursive::view::View {
    let url_edit = EditView::new()
        .on_edit(|siv, content, _| {
            dispatch_action(siv, UiAction::EndpointEdited(content.to_owned()));
        })
        .on_submit(|siv, _| dispatch_action(siv, UiAction::ConnectClicked))
        .with_name(ID_URL)
        .min_width(40);
    let url_gate = gated(framed(url_edit, "URL").full_width(), ID_URL_GATE);

    let history_btn = cursive::views::Button::new("...", show_history_dropdown);
    let history_gate = gated(PaddedView::lrtb(0, 0, 1, 0, history_btn), ID_HISTORY_GATE);

    let connect_btn = cursive::views::Button::new("Connect", |siv| {
        dispatch_action(siv, UiAction::ConnectClicked);
    })
    .with_name(ID_CONNECT_BTN);
    let disconnect_btn = cursive::views::Button::new("Disconnect", |siv| {
        dispatch_action(siv, UiAction::DisconnectClicked);
    })
    .with_name(ID_DISCONNECT_BTN);
    let quit_btn = cursive::views::Button::new("Quit", request_quit);

    let connect_gate = gated(PaddedView::lrtb(0, 0, 1, 0, connect_btn), ID_CONNECT_GATE);
    let disconnect_gate = gated(
        PaddedView::lrtb(0, 0, 1, 0, disconnect_btn),
        ID_DISCONNECT_GATE,
    );
    let quit_padded = PaddedView::lrtb(0, 0, 1, 0, quit_btn);

    LinearLayout::new(Orientation::Horizontal)
        .child(url_gate)
        .child(history_gate)
        .child(DummyView.fixed_width(2))
        .child(connect_gate)
        .child(DummyView.fixed_width(1))
        .child(disconnect_gate)
        .child(DummyView.fixed_width(2))
        .child(quit_padded)
}

fn show_history_dropdown(siv: &mut Cursive) {
    let history = siv
        .user_data::<TuiState>()
        .map(|st| st.engine.model.endpoint_history.clone())
        .unwrap_or_default();
    if history.is_empty() {
        push_dismissable(
            siv,
            Dialog::info("No URLs in history yet.").title("Recent URLs"),
        );
        return;
    }
    let mut select = SelectView::<String>::new();
    for url in &history {
        select.add_item(url.clone(), url.clone());
    }
    select.set_on_submit(|s, url: &String| {
        let chosen = url.clone();
        s.pop_layer();
        dispatch_action(s, UiAction::EndpointEdited(chosen));
        s.focus_name(ID_URL).ok();
    });
    let dialog = Dialog::around(select.scrollable())
        .title("Recent URLs (Enter to pick, Esc to cancel)")
        .dismiss_button("Cancel");
    push_dismissable(siv, dialog);
}

fn remove_layer_with(siv: &mut Cursive, name: &str) {
    let screen = siv.screen_mut();
    if let Some(pos) = screen.find_layer_from_name(name) {
        screen.remove_layer(pos);
    }
}

fn push_dismissable<V: cursive::view::View + 'static>(siv: &mut Cursive, view: V) {
    let wrapped = OnEventView::new(view).on_pre_event(Key::Esc, |s| {
        s.pop_layer();
    });
    siv.add_layer(wrapped);
}

fn build_tree_view() -> impl cursive::view::View {
    let select = SelectView::<TreeItem>::new()
        .on_submit(|siv, item: &TreeItem| {
            let node = item.node_id.clone();
            dispatch_action(siv, UiAction::NodeSelected(node.clone()));
            if item.has_children {
                dispatch_action(siv, UiAction::NodeToggleExpand(node));
            }
        })
        .with_name(ID_TREE)
        .scrollable();

    OnEventView::new(select)
        .on_pre_event_inner('j', |_, _| {
            Some(EventResult::with_cb(|siv| {
                siv.call_on_name(ID_TREE, |v: &mut SelectView<TreeItem>| {
                    v.select_down(1);
                });
            }))
        })
        .on_pre_event_inner('k', |_, _| {
            Some(EventResult::with_cb(|siv| {
                siv.call_on_name(ID_TREE, |v: &mut SelectView<TreeItem>| {
                    v.select_up(1);
                });
            }))
        })
}

fn build_attrs_view() -> impl cursive::view::View {
    SelectView::<String>::new().with_name(ID_ATTRS).scrollable()
}

fn build_refs_view() -> impl cursive::view::View {
    SelectView::<NodeId>::new()
        .on_submit(|siv, target: &NodeId| {
            if !target.is_null() {
                dispatch_action(siv, UiAction::NodeSelected(target.clone()));
            }
        })
        .with_name(ID_REFS)
        .scrollable()
}

fn build_subs_view() -> impl cursive::view::View {
    SelectView::<NodeId>::new()
        .on_submit(|siv, target: &NodeId| {
            if !target.is_null() {
                dispatch_action(siv, UiAction::NodeSelected(target.clone()));
            }
        })
        .with_name(ID_SUBS)
        .scrollable()
}

fn build_log_view() -> impl cursive::view::View {
    let inner: ScrollView<TextView> = TextView::new("").scrollable();
    inner
        .scroll_strategy(cursive::view::ScrollStrategy::StickToBottom)
        .with_name(ID_LOG)
}

fn install_global_keys(siv: &mut Cursive) {
    siv.clear_global_callbacks(Event::CtrlChar('c'));
    siv.set_on_pre_event(Event::CtrlChar('c'), request_quit);
    siv.add_global_callback('q', request_quit);
    siv.add_global_callback(
        Key::Esc,
        unless_dialog_open(|s| dispatch_action(s, UiAction::ClearSelection)),
    );
    siv.add_global_callback(
        'r',
        unless_dialog_open(|s| dispatch_action(s, UiAction::RefreshClicked)),
    );
    siv.add_global_callback(
        'p',
        unless_dialog_open(|s| {
            if let Some(node) = current_selection(s) {
                dispatch_action(s, UiAction::CopyPath(node));
            } else {
                tracing::warn!("no node selected; nothing to copy");
            }
        }),
    );
    siv.add_global_callback(
        'n',
        unless_dialog_open(|s| {
            if let Some(node) = current_selection(s) {
                dispatch_action(s, UiAction::CopyNodeId(node));
            } else {
                tracing::warn!("no node selected; nothing to copy");
            }
        }),
    );
    siv.add_global_callback(
        'v',
        unless_dialog_open(|s| dispatch_action(s, UiAction::CopyNodeValue)),
    );
    siv.add_global_callback(
        'c',
        unless_dialog_open(|s| {
            if let Some(node) = current_selection(s) {
                dispatch_action(s, UiAction::OpenMethodCall(node));
            } else {
                tracing::warn!("no node selected; select a Method node first");
            }
        }),
    );
    siv.add_global_callback(
        's',
        unless_dialog_open(|s| {
            let Some(node) = current_selection(s) else {
                tracing::warn!("no node selected; press Enter on a tree node first");
                return;
            };
            dispatch_action(s, UiAction::Subscribe(node));
        }),
    );
    siv.add_global_callback(
        'S',
        unless_dialog_open(|s| {
            let Some(node) = current_selection(s) else {
                return;
            };
            let subscribed = s
                .user_data::<TuiState>()
                .map(|st| {
                    st.engine
                        .model
                        .subscriptions
                        .iter()
                        .any(|r| r.node_id == node)
                })
                .unwrap_or(false);
            if !subscribed {
                return;
            }
            dispatch_action(s, UiAction::Unsubscribe(node));
        }),
    );
    siv.add_global_callback(
        'e',
        unless_dialog_open(|s| {
            let Some(node) = current_selection(s) else {
                tracing::warn!("no node selected; press Enter on a tree node first");
                return;
            };
            let Some(attr_name) = attr_cursor_name(s) else {
                tracing::warn!("no attribute under cursor in Attributes pane");
                return;
            };
            dispatch_action(s, UiAction::OpenAttributeEdit { node, attr_name });
        }),
    );
    siv.add_global_callback('?', unless_dialog_open(show_help));
}

fn unless_dialog_open(action: fn(&mut Cursive)) -> impl Fn(&mut Cursive) {
    move |siv| {
        if siv.screen().len() <= 1 {
            action(siv);
        }
    }
}

fn current_selection(siv: &mut Cursive) -> Option<NodeId> {
    siv.user_data::<TuiState>()
        .and_then(|st| st.engine.model.selected.clone())
}

fn attr_cursor_name(siv: &mut Cursive) -> Option<String> {
    siv.call_on_name(ID_ATTRS, |v: &mut SelectView<String>| {
        v.selection().map(|s| (*s).clone())
    })
    .flatten()
    .filter(|s| !s.is_empty())
}

fn show_help(siv: &mut Cursive) {
    push_dismissable(siv, Dialog::info(args::KEY_HELP).title("Keys"));
}

#[derive(Clone)]
struct TreeItem {
    node_id: NodeId,
    has_children: bool,
}

fn refresh_all(siv: &mut Cursive) {
    maybe_init_sizes(siv);
    let snapshot = siv
        .user_data::<TuiState>()
        .map(|st| snapshot_model(&st.engine.model));
    let Some(snap) = snapshot else { return };
    refresh_title(siv, &snap);
    refresh_url(siv, &snap);
    refresh_tree(siv, &snap);
    refresh_attrs(siv, &snap);
    refresh_refs(siv, &snap);
    refresh_subs(siv, &snap.subs_rows);
    refresh_log(siv, &snap.log_text);
    refresh_focus_gates(siv, &snap);
    track_connection_change(siv);
}

fn refresh_focus_gates(siv: &mut Cursive, snap: &ModelSnapshot) {
    let c = snap.connection;
    let disconnected = matches!(c, ConnectionState::Disconnected);
    let in_session = matches!(
        c,
        ConnectionState::Connected
            | ConnectionState::Connecting
            | ConnectionState::Reconnecting
            | ConnectionState::Disconnecting
    );
    let connected = matches!(c, ConnectionState::Connected);
    set_gate(siv, ID_URL_GATE, disconnected);
    set_gate(siv, ID_HISTORY_GATE, disconnected);
    set_gate(siv, ID_CONNECT_GATE, disconnected);
    set_gate(siv, ID_DISCONNECT_GATE, in_session);
    set_gate(siv, ID_TREE_GATE, connected);
    set_gate(siv, ID_ATTRS_GATE, connected);
    set_gate(siv, ID_REFS_GATE, connected);
    set_gate(siv, ID_SUBS_GATE, connected);
}

fn set_gate(siv: &mut Cursive, name: &str, enabled: bool) {
    siv.call_on_name(name, |g: &mut FocusGate<BoxedView>| g.set_enabled(enabled));
}

fn track_connection_change(siv: &mut Cursive) {
    let Some(st) = siv.user_data::<TuiState>() else {
        return;
    };
    let current = st.engine.model.connection;
    if st.last_connection == current {
        return;
    }
    st.last_connection = current;
    if current == ConnectionState::Connected
        && let Some(path) = st.cli_path.take()
    {
        tracing::info!("navigating to --path {path}");
        let ctx = st.ctx.clone();
        st.engine.navigate_to_textual_path(&ctx, path);
    }
    let target = match current {
        ConnectionState::Disconnected => ID_CONNECT_BTN,
        ConnectionState::Connecting
        | ConnectionState::Reconnecting
        | ConnectionState::Disconnecting => ID_DISCONNECT_BTN,
        ConnectionState::Connected => ID_TREE,
    };
    siv.focus_name(target).ok();
}

struct ModelSnapshot {
    endpoint_url: String,
    connection: ConnectionState,
    tree_rows: Vec<TreeRow>,
    selected: Option<NodeId>,
    attrs_rows: Vec<AttrRow>,
    attrs_empty_text: String,
    refs_rows: Vec<RefRow>,
    refs_loading: bool,
    refs_error: Option<String>,
    subs_rows: Vec<SubRow>,
    log_text: String,
}

struct TreeRow {
    item: TreeItem,
    label: StyledString,
}

struct RefRow {
    target: NodeId,
    label: String,
}

struct SubRow {
    node_id: NodeId,
    label: String,
}

struct AttrRow {
    attr_name: String,
    label: String,
}

fn snapshot_model(model: &AppModel) -> ModelSnapshot {
    let (attrs_rows, attrs_empty_text) = build_attrs_rows(model);
    ModelSnapshot {
        endpoint_url: model.endpoint_url.clone(),
        connection: model.connection,
        tree_rows: build_tree_rows(model),
        selected: model.selected.clone(),
        attrs_rows,
        attrs_empty_text,
        refs_rows: build_refs_rows(model),
        refs_loading: model.references_loading,
        refs_error: model.references_error.clone(),
        subs_rows: build_subs_rows(model),
        log_text: build_log_text(model),
    }
}

fn refresh_title(siv: &mut Cursive, snap: &ModelSnapshot) {
    let state = match snap.connection {
        ConnectionState::Disconnected => "Disconnected".to_string(),
        ConnectionState::Connecting => "Connecting…".to_string(),
        ConnectionState::Connected => "Connected".to_string(),
        ConnectionState::Reconnecting => "⚠ Connection lost, Attempting to reconnect…".to_string(),
        ConnectionState::Disconnecting => "Disconnecting…".to_string(),
    };
    siv.call_on_name(ID_TITLE, |v: &mut TextView| {
        v.set_content(format!("OPC UA Client: {state}"));
    });
}

fn refresh_url(siv: &mut Cursive, snap: &ModelSnapshot) {
    let current = siv
        .call_on_name(ID_URL, |v: &mut EditView| v.get_content().to_string())
        .unwrap_or_default();
    if current != snap.endpoint_url {
        siv.call_on_name(ID_URL, |v: &mut EditView| {
            v.set_content(snap.endpoint_url.clone());
        });
    }
}

fn refresh_tree(siv: &mut Cursive, snap: &ModelSnapshot) {
    let last_applied = siv
        .user_data::<TuiState>()
        .and_then(|st| st.last_applied_selection.clone());
    let preserved_id = siv
        .call_on_name(ID_TREE, |v: &mut SelectView<TreeItem>| {
            v.selection().map(|arc| arc.node_id.clone())
        })
        .flatten();

    // Auto-jump the cursor only when model.selected has *changed* since the
    // last refresh. Otherwise keep the SelectView's current cursor — so j/k
    // navigation isn't yanked back to the selected node by every log line.
    let target = if snap.selected != last_applied && snap.selected.is_some() {
        snap.selected.clone()
    } else {
        preserved_id
    };

    siv.call_on_name(ID_TREE, |v: &mut SelectView<TreeItem>| {
        v.clear();
        for row in &snap.tree_rows {
            v.add_item(row.label.clone(), row.item.clone());
        }
        if let Some(t) = target.as_ref()
            && let Some(idx) = snap.tree_rows.iter().position(|r| &r.item.node_id == t)
        {
            v.set_selection(idx);
        }
    });

    if let Some(st) = siv.user_data::<TuiState>() {
        st.last_applied_selection = snap.selected.clone();
    }
}

fn refresh_attrs(siv: &mut Cursive, snap: &ModelSnapshot) {
    siv.call_on_name(ID_ATTRS, |v: &mut SelectView<String>| {
        let cursor = v.selection().map(|n| (*n).clone());
        v.clear();
        if snap.attrs_rows.is_empty() {
            v.add_item(snap.attrs_empty_text.clone(), String::new());
            return;
        }
        for row in &snap.attrs_rows {
            v.add_item(row.label.clone(), row.attr_name.clone());
        }
        if let Some(c) = cursor
            && let Some(idx) = snap.attrs_rows.iter().position(|r| r.attr_name == c)
        {
            v.set_selection(idx);
        }
    });
}

fn refresh_refs(siv: &mut Cursive, snap: &ModelSnapshot) {
    siv.call_on_name(ID_REFS, |v: &mut SelectView<NodeId>| {
        let cursor = v.selected_id();
        v.clear();
        if snap.refs_loading {
            v.add_item("(loading…)", NodeId::null());
            return;
        }
        if let Some(e) = &snap.refs_error {
            v.add_item(
                format!("(read failed: {e} — press r to retry)"),
                NodeId::null(),
            );
            return;
        }
        for row in &snap.refs_rows {
            v.add_item(row.label.clone(), row.target.clone());
        }
        if snap.refs_rows.is_empty() {
            v.add_item("(no references)", NodeId::null());
        }
        if let Some(idx) = cursor
            && idx < v.len()
        {
            v.set_selection(idx);
        }
    });
}

fn refresh_subs(siv: &mut Cursive, subs_rows: &[SubRow]) {
    siv.call_on_name(ID_SUBS, |v: &mut SelectView<NodeId>| {
        let cursor = v.selection().map(|n| (*n).clone());
        v.clear();
        if subs_rows.is_empty() {
            v.add_item(
                "(no subscriptions — press s on a node to subscribe)",
                NodeId::null(),
            );
            return;
        }
        for row in subs_rows {
            v.add_item(row.label.clone(), row.node_id.clone());
        }
        if let Some(c) = cursor
            && let Some(idx) = subs_rows.iter().position(|r| r.node_id == c)
        {
            v.set_selection(idx);
        }
    });
}

fn refresh_log(siv: &mut Cursive, log_text: &str) {
    siv.call_on_name(ID_LOG, |v: &mut ScrollView<TextView>| {
        let follow = v.is_at_bottom();
        v.get_inner_mut().set_content(log_text.to_owned());
        if follow {
            v.scroll_to_bottom();
        }
    });
}

fn build_tree_rows(model: &AppModel) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    if !matches!(
        model.connection,
        ConnectionState::Connected | ConnectionState::Reconnecting
    ) {
        return rows;
    }
    let label = "Root".to_string();
    let root = model.root_node.clone();
    let selected = model.selected.as_ref();
    let has_children = model
        .tree
        .children
        .get(&root)
        .map(|c| !c.is_empty())
        .unwrap_or(true);
    rows.push(TreeRow {
        item: TreeItem {
            node_id: root.clone(),
            has_children,
        },
        label: format_row(
            0,
            RowState {
                expanded: model.tree.expanded.contains(&root),
                loading: model.tree.loading.contains(&root),
                has_children,
                selected: selected == Some(&root),
            },
            &label,
        ),
    });
    push_children(model, &root, 1, selected, &mut rows);
    rows
}

fn push_children(
    model: &AppModel,
    parent: &NodeId,
    depth: usize,
    selected: Option<&NodeId>,
    rows: &mut Vec<TreeRow>,
) {
    if !model.tree.expanded.contains(parent) {
        return;
    }
    let Some(children) = model.tree.children.get(parent) else {
        return;
    };
    for child in children {
        let expanded = model.tree.expanded.contains(&child.node_id);
        let label = format_row(
            depth,
            RowState {
                expanded,
                loading: model.tree.loading.contains(&child.node_id),
                has_children: child.has_children,
                selected: selected == Some(&child.node_id),
            },
            &child.display_name,
        );
        rows.push(TreeRow {
            item: TreeItem {
                node_id: child.node_id.clone(),
                has_children: child.has_children,
            },
            label,
        });
        if expanded {
            push_children(model, &child.node_id, depth + 1, selected, rows);
        }
    }
}

struct RowState {
    expanded: bool,
    loading: bool,
    has_children: bool,
    selected: bool,
}

fn format_row(depth: usize, state: RowState, label: &str) -> StyledString {
    let arrow = if state.loading {
        "⋯ "
    } else if !state.has_children {
        "  "
    } else if state.expanded {
        "▾ "
    } else {
        "▸ "
    };
    let text = format!("{}{arrow}{label}", indent(depth));
    if state.selected {
        StyledString::styled(text, selected_row_style())
    } else {
        StyledString::plain(text)
    }
}

fn selected_row_style() -> Style {
    Style {
        effects: Effects::only(Effect::Bold),
        color: ColorStyle::front(Color::Light(BaseColor::Cyan)),
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

fn build_attrs_rows(model: &AppModel) -> (Vec<AttrRow>, String) {
    let Some(summary) = model.node_summary.as_ref() else {
        let empty = match (&model.summary_error, model.selected.is_some()) {
            (Some(e), _) => format!("Read failed: {e} — press r to retry"),
            (None, true) => "Loading attributes…".to_string(),
            (None, false) => "Select a node in the tree to view its attributes.".to_string(),
        };
        return (Vec::new(), empty);
    };
    let name_width = summary
        .attributes
        .iter()
        .map(|a| a.name.chars().count())
        .max()
        .unwrap_or(0);
    let rows = summary
        .attributes
        .iter()
        .map(|a| AttrRow {
            attr_name: a.name.clone(),
            label: format!(
                "{:<width$} : {}",
                a.name,
                a.value.format_inline(),
                width = name_width
            ),
        })
        .collect();
    (rows, String::new())
}

fn build_refs_rows(model: &AppModel) -> Vec<RefRow> {
    let Some(refs) = model.references.as_ref() else {
        return Vec::new();
    };
    let ref_type_width = refs
        .iter()
        .map(|r| r.reference_type.chars().count())
        .max()
        .unwrap_or(0);
    let name_width = refs
        .iter()
        .map(|r| r.target_display_name.chars().count())
        .max()
        .unwrap_or(0);
    refs.iter()
        .map(|r| {
            let arrow = if r.is_forward { "→" } else { "←" };
            let label = format!(
                "{arrow} {:<ref_w$}  {:<name_w$}  {}",
                r.reference_type,
                r.target_display_name,
                r.target_node_id,
                ref_w = ref_type_width,
                name_w = name_width,
            );
            RefRow {
                target: r.target_node_id.clone(),
                label,
            }
        })
        .collect()
}

fn build_subs_rows(model: &AppModel) -> Vec<SubRow> {
    if model.subscriptions.is_empty() {
        return Vec::new();
    }
    let name_width = model
        .subscriptions
        .iter()
        .map(|r| r.display_name.chars().count())
        .max()
        .unwrap_or(0);
    let value_width = model
        .subscriptions
        .iter()
        .map(|r| r.value.chars().count())
        .max()
        .unwrap_or(0)
        .min(40);
    model
        .subscriptions
        .iter()
        .map(|r| {
            let ts = r.timestamp.as_deref().unwrap_or("");
            let label = format!(
                "{:<name_w$}  {:<val_w$}  {}",
                r.display_name,
                truncate(&r.value, 40),
                ts,
                name_w = name_width,
                val_w = value_width,
            );
            SubRow {
                node_id: r.node_id.clone(),
                label,
            }
        })
        .collect()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn build_log_text(model: &AppModel) -> String {
    let mut out = String::new();
    for line in &model.log {
        let lvl = match line.level {
            LogLevel::Error => "ERROR",
            LogLevel::Warn => "WARN ",
            LogLevel::Info => "INFO ",
            LogLevel::Debug => "DEBUG",
            LogLevel::Trace => "TRACE",
        };
        let _ = writeln!(out, "[{lvl}] {}: {}", line.target, line.message);
    }
    out
}
