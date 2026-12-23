use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window,
    assets::IconName as LucideIcon,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
        StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        empty::{
            Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
        },
        h_flex,
        input::{Editor, EditorState, Input, InputEvent, InputState, Textarea, TextareaState},
        resizable::{h_resizable, resizable_panel, v_resizable},
        scroll::ScrollableElement as _,
        switch::Switch,
        tab::{Tab, TabBar},
        tag::{Tag, TagVariant},
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use testrix_core::HttpRequestDoc;
use testrix_proxy::{
    CaManager, CaStatus, CaptureKind, CapturedExchange, CapturedHeader, ContentCategory,
    DEFAULT_MAX_EXCHANGES, ProxyConfig, ProxyEvent, ProxyHandle, SystemProxyManager,
    default_bypass_rules, default_proxy_dir, exchange_to_curl, exchange_to_request_doc,
    export_har_1_2, install_ca_in_os, remove_ca_from_os, start_proxy_server, unbounded_channel,
};

use crate::theme_helpers::{format_bytes, status_badge};

/// Fixed tab key enforcing at most one Proxy Interceptor tab in the workbench.
pub(crate) const PROXY_TAB_KEY: &str = "proxy:inspector";

#[derive(Clone, Debug)]
pub(crate) enum ProxyTabEvent {
    OpenAsRequest(HttpRequestDoc),
    StateChanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProxyViewMode {
    Traffic,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProxyGroupMode {
    Process,
    Host,
    Category,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusFilter {
    All,
    S2xx,
    S3xx,
    S4xx,
    S5xx,
    Error,
}

impl StatusFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::S2xx => "2xx",
            Self::S3xx => "3xx",
            Self::S4xx => "4xx",
            Self::S5xx => "5xx",
            Self::Error => "Err",
        }
    }

    fn matches(self, ex: &CapturedExchange) -> bool {
        match self {
            Self::All => true,
            Self::S2xx => ex.status_code.is_some_and(|c| (200..300).contains(&c)),
            Self::S3xx => ex.status_code.is_some_and(|c| (300..400).contains(&c)),
            Self::S4xx => ex.status_code.is_some_and(|c| (400..500).contains(&c)),
            Self::S5xx => ex.status_code.is_some_and(|c| (500..600).contains(&c)),
            Self::Error => ex.error.is_some() || ex.kind == CaptureKind::TlsError,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InspectorSection {
    Overview,
    ReqHeaders,
    ReqBody,
    RespHeaders,
    RespBody,
}

struct GroupEntry {
    key: String,
    label: String,
    subtitle: Option<String>,
    count: usize,
}

/// Singleton workbench tab for configuring the local HTTP/HTTPS MITM proxy, managing the Root CA,
/// toggling OS system proxy interception, and inspecting/classifying/exporting captured traffic.
pub(crate) struct ProxyTabView {
    proxy_dir: PathBuf,
    config: ProxyConfig,
    ca: Option<Arc<CaManager>>,
    ca_status: Option<CaStatus>,
    ca_error: Option<String>,
    proxy_handle: Option<ProxyHandle>,
    system_proxy: SystemProxyManager,
    exchanges: Vec<CapturedExchange>,
    exchange_index: HashMap<u64, usize>,
    selected_exchange_id: Option<u64>,
    view_mode: ProxyViewMode,
    group_mode: ProxyGroupMode,
    selected_group_key: Option<String>,
    status_filter: StatusFilter,
    method_filter: Option<&'static str>,
    newest_first: bool,
    inspector_section: InspectorSection,
    search_input: Entity<InputState>,
    host_input: Entity<InputState>,
    port_input: Entity<InputState>,
    max_body_mb_input: Entity<InputState>,
    bypass_textarea: Entity<TextareaState>,
    req_body_editor: Entity<EditorState>,
    resp_body_editor: Entity<EditorState>,
    last_req_editor_key: Option<(u64, usize, bool)>,
    last_resp_editor_key: Option<(u64, usize, bool)>,
    status_banner: Option<(String, bool)>,
    poll_generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ProxyTabEvent> for ProxyTabView {}

impl ProxyTabView {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_dir(default_proxy_dir(), true, window, cx)
    }

    pub(crate) fn new_with_dir(
        proxy_dir: PathBuf,
        recover_system_proxy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = ProxyConfig::load(&proxy_dir);
        let mut system_proxy = SystemProxyManager::new(&proxy_dir);
        let mut status_banner = None;

        if recover_system_proxy {
            match system_proxy.recover_if_dirty() {
                Ok(true) => {
                    status_banner = Some((
                        crate::i18n::t("proxy_recovered_banner").to_string(),
                        false,
                    ));
                }
                Ok(false) => {}
                Err(err) => {
                    status_banner = Some((
                        format!("Failed restoring previous system proxy: {err}"),
                        true,
                    ));
                }
            }
        }

        let (ca, ca_status, ca_error) = match CaManager::load_or_generate(proxy_dir.clone()) {
            Ok(mgr) => {
                let status = mgr.status();
                (Some(Arc::new(mgr)), Some(status), None)
            }
            Err(err) => (None, None, Some(err.to_string())),
        };

        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("proxy_search_placeholder"))
        });
        let host_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1")
                .default_value(config.bind_host.clone())
        });
        let port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("8899")
                .default_value(config.port.to_string())
        });
        let max_mb = (config.max_body_bytes as f64 / (1024.0 * 1024.0)).max(0.25);
        let max_mb_str = if (max_mb.fract()).abs() < 0.01 {
            format!("{}", max_mb.round() as usize)
        } else {
            format!("{max_mb:.1}")
        };
        let max_body_mb_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("2")
                .default_value(max_mb_str)
        });
        let bypass_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("localhost\n*.apple.com\n192.168.0.0/16")
                .rows(7)
                .default_value(config.bypass_rules.join("\n"))
        });
        let req_body_editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .folding(true)
                .searchable(true)
                .replaceable(false)
                .default_value("")
        });
        let resp_body_editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .folding(true)
                .searchable(true)
                .replaceable(false)
                .default_value("")
        });

        let sub_search = cx.subscribe_in(
            &search_input,
            window,
            |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            },
        );

        Self {
            proxy_dir,
            config,
            ca,
            ca_status,
            ca_error,
            proxy_handle: None,
            system_proxy,
            exchanges: Vec::new(),
            exchange_index: HashMap::new(),
            selected_exchange_id: None,
            view_mode: ProxyViewMode::Traffic,
            group_mode: ProxyGroupMode::Process,
            selected_group_key: None,
            status_filter: StatusFilter::All,
            method_filter: None,
            newest_first: true,
            inspector_section: InspectorSection::Overview,
            search_input,
            host_input,
            port_input,
            max_body_mb_input,
            bypass_textarea,
            req_body_editor,
            resp_body_editor,
            last_req_editor_key: None,
            last_resp_editor_key: None,
            status_banner,
            poll_generation: 0,
            _subscriptions: vec![sub_search],
        }
    }

    pub(crate) fn tab_key(&self) -> String {
        PROXY_TAB_KEY.to_string()
    }

    pub(crate) fn title(&self) -> String {
        crate::i18n::t("proxy_tab_title").to_string()
    }

    pub(crate) fn is_dirty(&self) -> bool {
        false
    }

    pub(crate) fn is_running(&self) -> bool {
        self.proxy_handle
            .as_ref()
            .is_some_and(ProxyHandle::is_running)
    }

    pub(crate) fn is_system_proxy_active(&self) -> bool {
        self.system_proxy.is_active()
    }

    pub(crate) fn captured_count(&self) -> usize {
        self.exchanges.len()
    }

    pub(crate) fn listen_addr_label(&self) -> String {
        if let Some(handle) = &self.proxy_handle {
            handle.local_addr().to_string()
        } else {
            self.config.listen_addr_display()
        }
    }

    /// Stops the proxy server and restores OS system proxy settings unconditionally.
    /// Called on app exit so the user is never left with a dangling system proxy.
    pub(crate) fn shutdown(&mut self) {
        self.poll_generation = self.poll_generation.wrapping_add(1);
        if let Some(handle) = self.proxy_handle.take() {
            handle.stop();
        }
        if self.system_proxy.is_active() || self.system_proxy.has_pending_recovery() {
            if let Err(err) = self.system_proxy.restore() {
                tracing::warn!(error = %err, "failed restoring system proxy during shutdown");
            }
        }
    }

    fn read_settings_from_inputs(&mut self, cx: &App) -> Result<(), String> {
        let host = self.host_input.read(cx).value().trim().to_string();
        let host = if host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            host
        };
        let port_raw = self.port_input.read(cx).value().trim().to_string();
        let port: u16 = port_raw
            .parse()
            .map_err(|_| format!("Invalid port: `{port_raw}`"))?;

        let mb_raw = self.max_body_mb_input.read(cx).value().trim().to_string();
        let mb: f64 = mb_raw
            .parse()
            .ok()
            .filter(|v| *v > 0.0 && *v <= 64.0)
            .unwrap_or(2.0);
        let max_body_bytes = ((mb * 1024.0 * 1024.0).round() as usize).max(64 * 1024);

        let bypass_rules: Vec<String> = self
            .bypass_textarea
            .read(cx)
            .value()
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        self.config.bind_host = host;
        self.config.port = port;
        self.config.max_body_bytes = max_body_bytes;
        self.config.bypass_rules = bypass_rules;
        Ok(())
    }

    fn save_settings(&mut self, notify_ok: bool, cx: &mut Context<Self>) {
        if let Err(err) = self.read_settings_from_inputs(cx) {
            self.status_banner = Some((err, true));
            cx.notify();
            return;
        }
        if let Err(err) = self.config.save(&self.proxy_dir) {
            self.status_banner = Some((format!("Failed saving proxy config: {err}"), true));
        } else {
            if let Some(handle) = &self.proxy_handle {
                handle.update_bypass_rules(&self.config.bypass_rules);
            }
            if notify_ok {
                self.status_banner = Some((
                    crate::i18n::t("proxy_settings_saved").to_string(),
                    false,
                ));
            }
        }
        cx.notify();
    }

    fn start_proxy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        if let Err(err) = self.read_settings_from_inputs(cx) {
            self.status_banner = Some((err, true));
            cx.notify();
            return;
        }
        let _ = self.config.save(&self.proxy_dir);

        let ca = match self.ca.clone() {
            Some(ca) => ca,
            None => match CaManager::load_or_generate(self.proxy_dir.clone()) {
                Ok(mgr) => {
                    let arc = Arc::new(mgr);
                    self.ca_status = Some(arc.status());
                    self.ca_error = None;
                    self.ca = Some(Arc::clone(&arc));
                    arc
                }
                Err(err) => {
                    self.ca_error = Some(err.to_string());
                    self.status_banner = Some((format!("CA init failed: {err}"), true));
                    cx.notify();
                    return;
                }
            },
        };

        let (tx, mut rx) = unbounded_channel::<ProxyEvent>();
        let handle = match start_proxy_server(&self.config, ca, tx) {
            Ok(h) => h,
            Err(err) => {
                self.status_banner = Some((err.to_string(), true));
                cx.notify();
                return;
            }
        };

        let actual_addr = handle.local_addr();
        self.proxy_handle = Some(handle);
        self.poll_generation = self.poll_generation.wrapping_add(1);
        let poll_gen = self.poll_generation;

        if self.config.auto_system_proxy {
            let host = if self.config.bind_host == "0.0.0.0" {
                "127.0.0.1"
            } else {
                &self.config.bind_host
            };
            if let Err(err) =
                self.system_proxy
                    .enable(host, actual_addr.port(), &self.config.bypass_rules)
            {
                self.status_banner = Some((
                    format!("Proxy started on {actual_addr}, but system proxy failed: {err}"),
                    true,
                ));
            } else {
                self.status_banner = Some((
                    format!("Listening on {actual_addr} (System Proxy ON)"),
                    false,
                ));
            }
        } else {
            self.status_banner = Some((format!("Listening on {actual_addr}"), false));
        }

        // Background poller drains proxy events onto the UI entity without blocking GPUI.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                let mut batch = Vec::new();
                while let Ok(ev) = rx.try_recv() {
                    batch.push(ev);
                    if batch.len() >= 200 {
                        break;
                    }
                }
                let keep_going = this.update_in(cx, |view, window, cx| {
                    if view.poll_generation != poll_gen || !view.is_running() {
                        return false;
                    }
                    if !batch.is_empty() {
                        let mut changed = false;
                        for ev in batch {
                            match ev {
                                ProxyEvent::ExchangeUpdated(ex) => {
                                    view.upsert_exchange(*ex);
                                    changed = true;
                                }
                                ProxyEvent::Error(msg) => {
                                    view.status_banner = Some((msg, true));
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            view.sync_inspector_editors(window, cx);
                            cx.emit(ProxyTabEvent::StateChanged);
                            cx.notify();
                        }
                    }
                    true
                });
                match keep_going {
                    Ok(true) => {}
                    _ => break,
                }
            }
        })
        .detach();

        cx.emit(ProxyTabEvent::StateChanged);
        cx.notify();
    }

    fn stop_proxy(&mut self, cx: &mut Context<Self>) {
        self.poll_generation = self.poll_generation.wrapping_add(1);
        if let Some(handle) = self.proxy_handle.take() {
            handle.stop();
        }
        if self.system_proxy.is_active() {
            if let Err(err) = self.system_proxy.restore() {
                self.status_banner = Some((
                    format!("Proxy stopped, but restoring system proxy failed: {err}"),
                    true,
                ));
            } else {
                self.status_banner = Some((
                    crate::i18n::t("proxy_stopped_restored").to_string(),
                    false,
                ));
            }
        } else {
            self.status_banner = Some((crate::i18n::t("proxy_stopped").to_string(), false));
        }
        cx.emit(ProxyTabEvent::StateChanged);
        cx.notify();
    }

    fn toggle_system_proxy(&mut self, enable: bool, cx: &mut Context<Self>) {
        if enable {
            let Some(handle) = &self.proxy_handle else {
                self.status_banner = Some((
                    crate::i18n::t("proxy_start_first_for_system").to_string(),
                    true,
                ));
                cx.notify();
                return;
            };
            let host = if self.config.bind_host == "0.0.0.0" {
                "127.0.0.1"
            } else {
                &self.config.bind_host
            };
            let port = handle.local_addr().port();
            match self.system_proxy.enable(host, port, &self.config.bypass_rules) {
                Ok(()) => {
                    self.status_banner = Some((
                        format!("System proxy enabled ({host}:{port})"),
                        false,
                    ));
                }
                Err(err) => {
                    self.status_banner = Some((format!("Failed enabling system proxy: {err}"), true));
                }
            }
        } else {
            match self.system_proxy.restore() {
                Ok(()) => {
                    self.status_banner = Some((
                        crate::i18n::t("proxy_system_restored").to_string(),
                        false,
                    ));
                }
                Err(err) => {
                    self.status_banner = Some((format!("Failed restoring system proxy: {err}"), true));
                }
            }
        }
        cx.emit(ProxyTabEvent::StateChanged);
        cx.notify();
    }

    fn upsert_exchange(&mut self, exchange: CapturedExchange) {
        if let Some(&ix) = self.exchange_index.get(&exchange.id)
            && ix < self.exchanges.len()
        {
            self.exchanges[ix] = exchange;
            return;
        }

        if self.exchanges.len() >= DEFAULT_MAX_EXCHANGES {
            let drop_count = DEFAULT_MAX_EXCHANGES / 10;
            let removed_ids: Vec<u64> = self
                .exchanges
                .drain(..drop_count)
                .map(|e| e.id)
                .collect();
            for id in removed_ids {
                if self.selected_exchange_id == Some(id) {
                    self.selected_exchange_id = None;
                }
            }
            self.exchange_index.clear();
            for (ix, ex) in self.exchanges.iter().enumerate() {
                self.exchange_index.insert(ex.id, ix);
            }
        }

        let ix = self.exchanges.len();
        self.exchange_index.insert(exchange.id, ix);
        if self.selected_exchange_id.is_none() {
            self.selected_exchange_id = Some(exchange.id);
        }
        self.exchanges.push(exchange);
    }

    fn clear_exchanges(&mut self, cx: &mut Context<Self>) {
        self.exchanges.clear();
        self.exchange_index.clear();
        self.selected_exchange_id = None;
        self.selected_group_key = None;
        self.last_req_editor_key = None;
        self.last_resp_editor_key = None;
        cx.emit(ProxyTabEvent::StateChanged);
        cx.notify();
    }

    fn add_host_to_bypass(&mut self, raw_host: &str, window: &mut Window, cx: &mut Context<Self>) {
        let host = raw_host
            .split(':')
            .next()
            .unwrap_or(raw_host)
            .trim()
            .to_ascii_lowercase();
        if host.is_empty() {
            return;
        }
        if !self
            .config
            .bypass_rules
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&host))
        {
            self.config.bypass_rules.push(host.clone());
            let joined = self.config.bypass_rules.join("\n");
            self.bypass_textarea.update(cx, |ta, cx| {
                ta.set_value(joined, window, cx);
            });
            let _ = self.config.save(&self.proxy_dir);
            if let Some(handle) = &self.proxy_handle {
                handle.update_bypass_rules(&self.config.bypass_rules);
            }
            self.status_banner = Some((format!("Added `{host}` to bypass rules."), false));
        } else {
            self.status_banner = Some((format!("`{host}` is already in bypass rules."), false));
        }
        cx.notify();
    }

    fn reset_bypass_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let defaults = default_bypass_rules();
        self.config.bypass_rules = defaults.clone();
        self.bypass_textarea.update(cx, |ta, cx| {
            ta.set_value(defaults.join("\n"), window, cx);
        });
        let _ = self.config.save(&self.proxy_dir);
        if let Some(handle) = &self.proxy_handle {
            handle.update_bypass_rules(&self.config.bypass_rules);
        }
        self.status_banner = Some(("Reset bypass rules to defaults.".to_string(), false));
        cx.notify();
    }

    fn refresh_ca_status(&mut self, cx: &mut Context<Self>) {
        if let Some(ca) = &self.ca {
            self.ca_status = Some(ca.status());
        }
        cx.notify();
    }

    fn install_ca(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ca) = self.ca.clone() else {
            return;
        };
        let path = ca.cert_path();
        self.status_banner = Some(("Installing CA certificate into OS trust store...".to_string(), false));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { install_ca_in_os(&path) })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(msg) => view.status_banner = Some((msg, false)),
                    Err(err) => view.status_banner = Some((err.to_string(), true)),
                }
                view.refresh_ca_status(cx);
            });
        })
        .detach();
    }

    fn remove_ca(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.status_banner = Some(("Removing CA certificate from OS trust store...".to_string(), false));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { remove_ca_from_os() })
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(msg) => view.status_banner = Some((msg, false)),
                    Err(err) => view.status_banner = Some((err.to_string(), true)),
                }
                view.refresh_ca_status(cx);
            });
        })
        .detach();
    }

    fn regenerate_ca(&mut self, cx: &mut Context<Self>) {
        let Some(ca) = &self.ca else {
            return;
        };
        match ca.regenerate() {
            Ok(status) => {
                self.ca_status = Some(status);
                self.status_banner = Some((
                    "Generated new Root CA. Re-install it in the OS trust store if needed."
                        .to_string(),
                    false,
                ));
            }
            Err(err) => {
                self.status_banner = Some((format!("Failed regenerating CA: {err}"), true));
            }
        }
        cx.notify();
    }

    fn prompt_export_ca(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ca) = self.ca.clone() else {
            return;
        };
        let prompt = cx.prompt_for_new_path(&self.proxy_dir, Some("testrix-proxy-ca.pem"));
        cx.spawn_in(window, async move |this, window| {
            let path = prompt.await.ok()?.ok()??;
            let res = ca.export_pem(&path);
            window
                .update(|window, cx| {
                    let _ = this.update(cx, |view, cx| match res {
                        Ok(()) => {
                            let msg = format!("Exported Root CA to {}.", path.display());
                            view.status_banner = Some((msg.clone(), false));
                            window.push_notification(msg, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            let msg = format!("Failed exporting CA: {err}");
                            view.status_banner = Some((msg.clone(), true));
                            window.push_notification(msg, cx);
                            cx.notify();
                        }
                    });
                })
                .ok()
        })
        .detach();
    }

    fn prompt_export_har(&mut self, only_selected: bool, window: &mut Window, cx: &mut Context<Self>) {
        let entries: Vec<CapturedExchange> = if only_selected {
            self.selected_exchange().into_iter().cloned().collect()
        } else {
            self.filtered_exchanges(cx)
                .into_iter()
                .cloned()
                .collect()
        };
        if entries.is_empty() {
            window.push_notification("No captured exchanges to export.", cx);
            return;
        }
        let har_json = export_har_1_2(&entries);
        let default_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| self.proxy_dir.clone());
        let suggested = if only_selected {
            "testrix-request.har"
        } else {
            "testrix-capture.har"
        };
        let prompt = cx.prompt_for_new_path(&default_dir, Some(suggested));
        let count = entries.len();
        cx.spawn_in(window, async move |_, window| {
            let path = prompt.await.ok()?.ok()??;
            let res = std::fs::write(&path, har_json.as_bytes())
                .map_err(|err| format!("Failed writing {}: {err}", path.display()));
            window
                .update(|window, cx| match res {
                    Ok(()) => {
                        window.push_notification(
                            format!("Exported {count} exchange(s) to {}.", path.display()),
                            cx,
                        );
                    }
                    Err(err) => window.push_notification(err, cx),
                })
                .ok()
        })
        .detach();
    }

    fn group_entries(&self) -> Vec<GroupEntry> {
        let mut counts: BTreeMap<String, (String, Option<String>, usize)> = BTreeMap::new();
        for ex in &self.exchanges {
            let (key, label, subtitle) = match self.group_mode {
                ProxyGroupMode::Process => {
                    if let Some(p) = &ex.process {
                        let name = if p.name.is_empty() {
                            format!("PID {}", p.pid)
                        } else {
                            p.name.clone()
                        };
                        (p.group_key(), name, Some(format!("PID {}", p.pid)))
                    } else {
                        ("unknown".to_string(), "Unknown".to_string(), None)
                    }
                }
                ProxyGroupMode::Host => (ex.host.clone(), ex.host.clone(), None),
                ProxyGroupMode::Category => (
                    ex.category.label().to_string(),
                    ex.category.label().to_string(),
                    None,
                ),
            };
            counts
                .entry(key)
                .and_modify(|entry| entry.2 += 1)
                .or_insert((label, subtitle, 1));
        }

        let mut list: Vec<GroupEntry> = counts
            .into_iter()
            .map(|(key, (label, subtitle, count))| GroupEntry {
                key,
                label,
                subtitle,
                count,
            })
            .collect();
        list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
        list
    }

    fn exchange_matches_group(&self, ex: &CapturedExchange) -> bool {
        let Some(selected) = self.selected_group_key.as_deref() else {
            return true;
        };
        match self.group_mode {
            ProxyGroupMode::Process => ex
                .process
                .as_ref()
                .map(|p| p.group_key())
                .unwrap_or_else(|| "unknown".to_string())
                == selected,
            ProxyGroupMode::Host => ex.host == selected,
            ProxyGroupMode::Category => ex.category.label() == selected,
        }
    }

    fn filtered_exchanges(&self, cx: &App) -> Vec<&CapturedExchange> {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        let mut out: Vec<&CapturedExchange> = self
            .exchanges
            .iter()
            .filter(|ex| {
                if !self.exchange_matches_group(ex) {
                    return false;
                }
                if !self.status_filter.matches(ex) {
                    return false;
                }
                if let Some(m) = self.method_filter
                    && !ex.method.eq_ignore_ascii_case(m)
                {
                    return false;
                }
                if query.is_empty() {
                    return true;
                }
                ex.url.to_lowercase().contains(&query)
                    || ex.host.to_lowercase().contains(&query)
                    || ex.path.to_lowercase().contains(&query)
                    || ex.method.to_lowercase().contains(&query)
                    || ex.process_label().to_lowercase().contains(&query)
                    || ex.category.label().to_lowercase().contains(&query)
                    || ex
                        .response_content_type
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&query)
                    || ex.response_body.text.to_lowercase().contains(&query)
            })
            .collect();
        if self.newest_first {
            out.reverse();
        }
        out
    }

    fn selected_exchange(&self) -> Option<&CapturedExchange> {
        let id = self.selected_exchange_id?;
        let &ix = self.exchange_index.get(&id)?;
        self.exchanges.get(ix)
    }

    fn sync_inspector_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ex) = self.selected_exchange().cloned() else {
            return;
        };
        let req_key = (ex.id, ex.request_body.decoded_bytes, ex.completed);
        if self.last_req_editor_key != Some(req_key) {
            self.last_req_editor_key = Some(req_key);
            let lang = ex.request_body.language.clone();
            let text = if ex.request_body.pretty_text.is_empty() {
                String::new()
            } else {
                ex.request_body.pretty_text.clone()
            };
            self.req_body_editor.update(cx, |ed, cx| {
                ed.set_highlighter(&lang, cx);
                ed.set_value(text, window, cx);
                ed.set_soft_wrap(ex.request_body.decoded_bytes < 256 * 1024, window, cx);
            });
        }

        let resp_key = (ex.id, ex.response_body.decoded_bytes, ex.completed);
        if self.last_resp_editor_key != Some(resp_key) {
            self.last_resp_editor_key = Some(resp_key);
            let lang = ex.response_body.language.clone();
            let text = if ex.response_body.pretty_text.is_empty() {
                String::new()
            } else {
                ex.response_body.pretty_text.clone()
            };
            self.resp_body_editor.update(cx, |ed, cx| {
                ed.set_highlighter(&lang, cx);
                ed.set_value(text, window, cx);
                ed.set_soft_wrap(ex.response_body.decoded_bytes < 256 * 1024, window, cx);
            });
        }
    }

    fn render_top_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running();
        let sys_on = self.system_proxy.is_active();
        let ca_trusted = self.ca_status.as_ref().is_some_and(|s| s.trusted_in_os);

        v_flex()
            .w_full()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(LucideIcon::ShieldCheck)
                                    .small()
                                    .text_color(if running {
                                        cx.theme().success
                                    } else {
                                        cx.theme().muted_foreground
                                    }),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(crate::i18n::t("proxy_tab_title")),
                            )
                            .child(
                                Tag::new()
                                    .with_variant(if running {
                                        TagVariant::Success
                                    } else {
                                        TagVariant::Secondary
                                    })
                                    .small()
                                    .child(if running {
                                        format!("{} {}", crate::i18n::t("proxy_running"), self.listen_addr_label())
                                    } else {
                                        crate::i18n::t("proxy_stopped").to_string()
                                    }),
                            )
                            .child(
                                Tag::new()
                                    .with_variant(if ca_trusted {
                                        TagVariant::Success
                                    } else {
                                        TagVariant::Warning
                                    })
                                    .outline()
                                    .small()
                                    .child(if ca_trusted {
                                        crate::i18n::t("proxy_ca_trusted")
                                    } else {
                                        crate::i18n::t("proxy_ca_untrusted")
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(crate::i18n::t("proxy_system_proxy")),
                                    )
                                    .child(
                                        Switch::new("proxy-system-toggle")
                                            .checked(sys_on)
                                            .on_change(cx.listener(|this, next: &bool, _, cx| {
                                                this.toggle_system_proxy(*next, cx);
                                            })),
                                    ),
                            )
                            .child(
                                if running {
                                    Button::new("proxy-start-stop-btn")
                                        .danger()
                                        .xsmall()
                                        .icon(LucideIcon::Square)
                                        .label(crate::i18n::t("proxy_stop"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_proxy(cx);
                                        }))
                                } else {
                                    Button::new("proxy-start-stop-btn")
                                        .primary()
                                        .xsmall()
                                        .icon(LucideIcon::Rocket)
                                        .label(crate::i18n::t("proxy_start"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_proxy(window, cx);
                                        }))
                                },
                            )
                            .child(
                                TabBar::new("proxy-mode-switch")
                                    .segmented()
                                    .small()
                                    .selected_index(match self.view_mode {
                                        ProxyViewMode::Traffic => 0,
                                        ProxyViewMode::Settings => 1,
                                    })
                                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                        this.view_mode = if *ix == 1 {
                                            ProxyViewMode::Settings
                                        } else {
                                            ProxyViewMode::Traffic
                                        };
                                        if this.view_mode == ProxyViewMode::Settings {
                                            this.refresh_ca_status(cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(Tab::new().label(crate::i18n::t("proxy_traffic")))
                                    .child(Tab::new().label(crate::i18n::t("proxy_settings_ca"))),
                            ),
                    ),
            )
            .when_some(self.status_banner.clone(), |col, (msg, is_err)| {
                col.child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1()
                        .justify_between()
                        .items_center()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .bg(if is_err {
                            cx.theme().danger.opacity(0.10)
                        } else {
                            cx.theme().primary.opacity(0.08)
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(if is_err {
                                    cx.theme().danger
                                } else {
                                    cx.theme().foreground
                                })
                                .child(msg),
                        )
                        .child(
                            Button::new("proxy-dismiss-banner")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.status_banner = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
    }

    fn render_traffic_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered_ids: Vec<CapturedExchange> = self
            .filtered_exchanges(cx)
            .into_iter()
            .cloned()
            .collect();
        let groups = self.group_entries();

        v_flex()
            .size_full()
            .min_h_0()
            .child(self.render_filter_bar(filtered_ids.len(), cx))
            .child(
                div().flex_1().min_h_0().w_full().child(
                    h_resizable("proxy-traffic-hsplit")
                        .child(
                            resizable_panel()
                                .size(px(230.))
                                .size_range(px(160.)..px(380.))
                                .flex_none()
                                .child(self.render_classification_sidebar(groups, cx)),
                        )
                        .child(
                            resizable_panel().child(
                                v_resizable("proxy-traffic-vsplit")
                                    .child(
                                        resizable_panel()
                                            .size(px(300.))
                                            .min_size(px(140.))
                                            .child(self.render_exchange_list(filtered_ids, cx)),
                                    )
                                    .child(
                                        resizable_panel()
                                            .min_size(px(180.))
                                            .child(self.render_exchange_inspector(cx)),
                                    ),
                            ),
                        ),
                ),
            )
    }

    fn render_filter_bar(&self, visible_count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.exchanges.len();
        h_flex()
            .w_full()
            .flex_none()
            .px_2()
            .py_1p5()
            .gap_1p5()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .w(px(240.))
                    .flex_none()
                    .child(Input::new(&self.search_input).xsmall().cleanable(true)),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .children(
                        [
                            StatusFilter::All,
                            StatusFilter::S2xx,
                            StatusFilter::S3xx,
                            StatusFilter::S4xx,
                            StatusFilter::S5xx,
                            StatusFilter::Error,
                        ]
                        .into_iter()
                        .map(|sf| {
                            let active = self.status_filter == sf;
                            let btn = Button::new(SharedString::from(format!(
                                "proxy-sf-{}",
                                sf.label()
                            )))
                            .xsmall()
                            .label(sf.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.status_filter = sf;
                                cx.notify();
                            }));
                            if active { btn.primary() } else { btn.ghost() }
                        }),
                    ),
            )
            .child(
                h_flex().gap_1().items_center().children(
                    [None, Some("GET"), Some("POST"), Some("PUT"), Some("DELETE"), Some("CONNECT")]
                        .into_iter()
                        .map(|mf| {
                            let active = self.method_filter == mf;
                            let label = mf.unwrap_or("All Method");
                            let btn = Button::new(SharedString::from(format!(
                                "proxy-mf-{label}"
                            )))
                            .xsmall()
                            .label(if mf.is_none() { "All" } else { label })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.method_filter = mf;
                                cx.notify();
                            }));
                            if active { btn.outline() } else { btn.ghost() }
                        }),
                ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{visible_count}/{total}")),
            )
            .child(
                Button::new("proxy-export-har-btn")
                    .outline()
                    .xsmall()
                    .icon(LucideIcon::Download)
                    .label(crate::i18n::t("proxy_export_har"))
                    .disabled(visible_count == 0)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.prompt_export_har(false, window, cx);
                    })),
            )
            .child(
                Button::new("proxy-clear-btn")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Delete)
                    .tooltip(crate::i18n::t("proxy_clear"))
                    .disabled(total == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_exchanges(cx);
                    })),
            )
    }

    fn render_classification_sidebar(
        &self,
        groups: Vec<GroupEntry>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total = self.exchanges.len();
        v_flex()
            .size_full()
            .min_h_0()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                div().p_1p5().border_b_1().border_color(cx.theme().border).child(
                    TabBar::new("proxy-group-mode")
                        .segmented()
                        .small()
                        .w_full()
                        .selected_index(match self.group_mode {
                            ProxyGroupMode::Process => 0,
                            ProxyGroupMode::Host => 1,
                            ProxyGroupMode::Category => 2,
                        })
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.group_mode = match ix {
                                1 => ProxyGroupMode::Host,
                                2 => ProxyGroupMode::Category,
                                _ => ProxyGroupMode::Process,
                            };
                            this.selected_group_key = None;
                            cx.notify();
                        }))
                        .child(Tab::new().label(crate::i18n::t("proxy_group_process")))
                        .child(Tab::new().label(crate::i18n::t("proxy_group_host")))
                        .child(Tab::new().label(crate::i18n::t("proxy_group_type"))),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_1()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .id("proxy-group-all")
                            .w_full()
                            .px_2()
                            .py_1()
                            .rounded(px(5.))
                            .cursor_pointer()
                            .justify_between()
                            .items_center()
                            .bg(if self.selected_group_key.is_none() {
                                cx.theme().accent
                            } else {
                                cx.theme().transparent
                            })
                            .hover(|s| s.bg(cx.theme().accent.opacity(0.6)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected_group_key = None;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .child(crate::i18n::t("proxy_all_traffic")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(total.to_string()),
                            ),
                    )
                    .children(groups.into_iter().map(|group| {
                        let is_selected =
                            self.selected_group_key.as_deref() == Some(group.key.as_str());
                        let key_for_click = group.key.clone();
                        h_flex()
                            .id(SharedString::from(format!("proxy-grp-{}", group.key)))
                            .w_full()
                            .px_2()
                            .py_1()
                            .rounded(px(5.))
                            .cursor_pointer()
                            .justify_between()
                            .items_center()
                            .gap_1()
                            .bg(if is_selected {
                                cx.theme().accent
                            } else {
                                cx.theme().transparent
                            })
                            .hover(|s| s.bg(cx.theme().accent.opacity(0.6)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_group_key = Some(key_for_click.clone());
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .truncate()
                                            .font_medium()
                                            .child(group.label),
                                    )
                                    .when_some(group.subtitle, |col, sub| {
                                        col.child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(sub),
                                        )
                                    }),
                            )
                            .child(
                                Tag::new()
                                    .with_variant(TagVariant::Secondary)
                                    .small()
                                    .child(group.count.to_string()),
                            )
                    })),
            )
    }

    fn render_exchange_list(
        &self,
        items: Vec<CapturedExchange>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if items.is_empty() {
            let empty_title = if self.is_running() {
                crate::i18n::t("proxy_waiting_title")
            } else {
                crate::i18n::t("proxy_idle_title")
            };
            let empty_desc = if self.is_running() {
                format!(
                    "{} http://{}",
                    crate::i18n::t("proxy_waiting_desc"),
                    self.listen_addr_label()
                )
            } else {
                crate::i18n::t("proxy_idle_desc").to_string()
            };
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(Icon::new(LucideIcon::Globe)),
                            )
                            .title(EmptyTitle::new().child(empty_title))
                            .description(EmptyDescription::new().child(empty_desc)),
                    ),
                )
                .into_any_element();
        }

        v_flex()
            .size_full()
            .min_h_0()
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary.opacity(0.4))
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().w(px(62.)).flex_none().child("Status"))
                    .child(div().w(px(68.)).flex_none().child("Method"))
                    .child(div().w(px(130.)).flex_none().child("Process"))
                    .child(div().flex_1().min_w_0().child("Host / Path"))
                    .child(div().w(px(74.)).flex_none().child("Type"))
                    .child(div().w(px(70.)).flex_none().child("Size"))
                    .child(div().w(px(64.)).flex_none().child("Time")),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .children(items.into_iter().map(|ex| {
                        let id = ex.id;
                        let selected = self.selected_exchange_id == Some(id);
                        let status_el = if let Some(code) = ex.status_code {
                            status_badge(code, "").into_any_element()
                        } else if ex.error.is_some() {
                            Tag::new()
                                .with_variant(TagVariant::Danger)
                                .small()
                                .child("ERR")
                                .into_any_element()
                        } else {
                            Tag::new()
                                .with_variant(TagVariant::Secondary)
                                .small()
                                .child("...")
                                .into_any_element()
                        };
                        let method_variant = match ex.method.as_str() {
                            "GET" => TagVariant::Success,
                            "POST" => TagVariant::Info,
                            "PUT" | "PATCH" => TagVariant::Warning,
                            "DELETE" => TagVariant::Danger,
                            _ => TagVariant::Secondary,
                        };
                        let host_path = if ex.path.is_empty() {
                            ex.host.clone()
                        } else {
                            format!("{}{}", ex.host, ex.path)
                        };
                        let size_text = if ex.kind == CaptureKind::TunnelBypass {
                            format_bytes(
                                ex.request_body.wire_bytes + ex.response_body.wire_bytes,
                            )
                        } else {
                            format_bytes(ex.response_body.wire_bytes)
                        };
                        let dur_text = ex
                            .duration_ms
                            .map(|ms| format!("{ms} ms"))
                            .unwrap_or_else(|| "…".to_string());

                        h_flex()
                            .id(SharedString::from(format!("proxy-row-{id}")))
                            .w_full()
                            .px_2()
                            .py_1()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(cx.theme().border.opacity(0.5))
                            .cursor_pointer()
                            .bg(if selected {
                                cx.theme().accent
                            } else {
                                cx.theme().transparent
                            })
                            .hover(|s| s.bg(cx.theme().accent.opacity(0.55)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.selected_exchange_id = Some(id);
                                this.sync_inspector_editors(window, cx);
                                cx.notify();
                            }))
                            .child(div().w(px(62.)).flex_none().child(status_el))
                            .child(
                                div().w(px(68.)).flex_none().child(
                                    Tag::new()
                                        .with_variant(method_variant)
                                        .outline()
                                        .small()
                                        .child(ex.method.clone()),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(130.))
                                    .flex_none()
                                    .text_xs()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(ex.process_label()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .truncate()
                                    .child(host_path),
                            )
                            .child(
                                div().w(px(74.)).flex_none().child(
                                    Tag::new()
                                        .with_variant(match ex.category {
                                            ContentCategory::EventStream
                                            | ContentCategory::WebSocket => TagVariant::Primary,
                                            ContentCategory::Tunnel => TagVariant::Secondary,
                                            _ => TagVariant::Secondary,
                                        })
                                        .outline()
                                        .small()
                                        .child(ex.category.label()),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(70.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(size_text),
                            )
                            .child(
                                div()
                                    .w(px(64.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(dur_text),
                            )
                    })),
            )
            .into_any_element()
    }

    fn render_exchange_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ex) = self.selected_exchange().cloned() else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(crate::i18n::t("proxy_select_request_hint"))
                .into_any_element();
        };

        let can_open_as_req =
            matches!(ex.kind, CaptureKind::Http | CaptureKind::HttpsMitm | CaptureKind::WebSocket);
        let ex_for_open = ex.clone();
        let ex_for_curl = ex.clone();
        let host_for_bypass = ex.host.clone();

        v_flex()
            .size_full()
            .min_h_0()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_2()
                            .items_center()
                            .child(
                                Tag::new()
                                    .with_variant(TagVariant::Secondary)
                                    .outline()
                                    .small()
                                    .child(ex.kind.label()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child(ex.method.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .truncate()
                                    .flex_1()
                                    .min_w_0()
                                    .child(ex.url.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .items_center()
                            .when(can_open_as_req, |row| {
                                row.child(
                                    Button::new("proxy-open-as-request-btn")
                                        .primary()
                                        .xsmall()
                                        .icon(LucideIcon::FilePlus)
                                        .label(crate::i18n::t("proxy_open_as_request"))
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            let doc = exchange_to_request_doc(&ex_for_open);
                                            cx.emit(ProxyTabEvent::OpenAsRequest(doc));
                                        })),
                                )
                            })
                            .child(
                                Button::new("proxy-copy-curl-btn")
                                    .outline()
                                    .xsmall()
                                    .icon(LucideIcon::FileCode)
                                    .label("cURL")
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        let curl = exchange_to_curl(&ex_for_curl);
                                        cx.write_to_clipboard(ClipboardItem::new_string(curl));
                                        window.push_notification("Copied cURL command.", cx);
                                    })),
                            )
                            .child(
                                Button::new("proxy-add-bypass-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(LucideIcon::ShieldBan)
                                    .label(crate::i18n::t("proxy_bypass_host"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.add_host_to_bypass(&host_for_bypass, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("proxy-export-one-har-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(LucideIcon::Download)
                                    .tooltip(crate::i18n::t("proxy_export_har"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.prompt_export_har(true, window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex_none()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        TabBar::new("proxy-inspector-tabs")
                            .underline()
                            .small()
                            .selected_index(match self.inspector_section {
                                InspectorSection::Overview => 0,
                                InspectorSection::ReqHeaders => 1,
                                InspectorSection::ReqBody => 2,
                                InspectorSection::RespHeaders => 3,
                                InspectorSection::RespBody => 4,
                            })
                            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                                this.inspector_section = match ix {
                                    1 => InspectorSection::ReqHeaders,
                                    2 => InspectorSection::ReqBody,
                                    3 => InspectorSection::RespHeaders,
                                    4 => InspectorSection::RespBody,
                                    _ => InspectorSection::Overview,
                                };
                                this.sync_inspector_editors(window, cx);
                                cx.notify();
                            }))
                            .child(Tab::new().label("Overview"))
                            .child(
                                Tab::new().label(format!(
                                    "Req Headers ({})",
                                    ex.request_headers.len()
                                )),
                            )
                            .child(Tab::new().label(format!(
                                "Req Body ({})",
                                format_bytes(ex.request_body.decoded_bytes)
                            )))
                            .child(
                                Tab::new().label(format!(
                                    "Resp Headers ({})",
                                    ex.response_headers.len()
                                )),
                            )
                            .child(Tab::new().label(format!(
                                "Resp Body ({})",
                                format_bytes(ex.response_body.decoded_bytes)
                            ))),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(match self.inspector_section {
                        InspectorSection::Overview => self.render_overview(&ex, cx).into_any_element(),
                        InspectorSection::ReqHeaders => {
                            self.render_headers_table(&ex.request_headers, cx).into_any_element()
                        }
                        InspectorSection::ReqBody => self
                            .render_body_pane(&ex.request_body, &self.req_body_editor, cx)
                            .into_any_element(),
                        InspectorSection::RespHeaders => {
                            self.render_headers_table(&ex.response_headers, cx).into_any_element()
                        }
                        InspectorSection::RespBody => self
                            .render_body_pane(&ex.response_body, &self.resp_body_editor, cx)
                            .into_any_element(),
                    }),
            )
            .into_any_element()
    }

    fn render_overview(&self, ex: &CapturedExchange, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<(&'static str, String)> = vec![
            ("URL", ex.url.clone()),
            ("Method", ex.method.clone()),
            ("Mode", ex.kind.label().to_string()),
            ("Protocol", ex.http_version.clone()),
            (
                "Status",
                ex.status_code
                    .map(|c| format!("{c} {}", ex.reason))
                    .unwrap_or_else(|| ex.reason.clone()),
            ),
            ("Process", ex.process_label()),
            ("Category", ex.category.label().to_string()),
            (
                "Started At",
                ex.started_at.format("%Y-%m-%d %H:%M:%S%.3f UTC").to_string(),
            ),
            (
                "Duration",
                ex.duration_ms
                    .map(|ms| format!("{ms} ms"))
                    .unwrap_or_else(|| "In progress".to_string()),
            ),
            (
                "Request Size",
                format!(
                    "{} wire / {} decoded{}",
                    format_bytes(ex.request_body.wire_bytes),
                    format_bytes(ex.request_body.decoded_bytes),
                    if ex.request_body.truncated { " (truncated)" } else { "" }
                ),
            ),
            (
                "Response Size",
                format!(
                    "{} wire / {} decoded{}",
                    format_bytes(ex.response_body.wire_bytes),
                    format_bytes(ex.response_body.decoded_bytes),
                    if ex.response_body.truncated { " (truncated)" } else { "" }
                ),
            ),
            (
                "Content-Type",
                ex.response_content_type
                    .clone()
                    .or_else(|| ex.request_content_type.clone())
                    .unwrap_or_else(|| "—".to_string()),
            ),
            (
                "Content-Encoding",
                ex.response_body
                    .content_encoding
                    .clone()
                    .unwrap_or_else(|| "identity".to_string()),
            ),
        ];

        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .p_3()
            .gap_1p5()
            .when_some(ex.error.clone(), |col, err| {
                col.child(
                    div()
                        .p_2()
                        .mb_1()
                        .rounded(px(6.))
                        .bg(cx.theme().danger.opacity(0.12))
                        .border_1()
                        .border_color(cx.theme().danger.opacity(0.4))
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(err),
                )
            })
            .children(rows.into_iter().map(|(label, val)| {
                h_flex()
                    .gap_3()
                    .items_start()
                    .text_xs()
                    .child(
                        div()
                            .w(px(130.))
                            .flex_none()
                            .font_medium()
                            .text_color(cx.theme().muted_foreground)
                            .child(label),
                    )
                    .child(div().flex_1().min_w_0().child(val))
            }))
    }

    fn render_headers_table(
        &self,
        headers: &[CapturedHeader],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if headers.is_empty() {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("No headers.")
                .into_any_element();
        }
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .p_2()
            .children(headers.iter().map(|h| {
                h_flex()
                    .w_full()
                    .py_1()
                    .px_2()
                    .gap_3()
                    .border_b_1()
                    .border_color(cx.theme().border.opacity(0.5))
                    .text_xs()
                    .child(
                        div()
                            .w(px(210.))
                            .flex_none()
                            .font_semibold()
                            .text_color(cx.theme().primary)
                            .truncate()
                            .child(h.name.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(h.value.clone()))
            }))
            .into_any_element()
    }

    fn render_body_pane(
        &self,
        body: &testrix_proxy::CapturedBody,
        editor: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if body.decoded_bytes == 0 && body.text.is_empty() {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Empty body.")
                .into_any_element();
        }

        v_flex()
            .size_full()
            .min_h_0()
            .when(body.truncated || body.is_binary || body.content_encoding.is_some(), |col| {
                col.child(
                    h_flex()
                        .w_full()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary.opacity(0.4))
                        .when_some(body.content_encoding.clone(), |r, enc| {
                            r.child(
                                Tag::new()
                                    .with_variant(TagVariant::Info)
                                    .outline()
                                    .small()
                                    .child(format!("Decoded from {enc}")),
                            )
                        })
                        .when(body.is_binary, |r| {
                            r.child(
                                Tag::new()
                                    .with_variant(TagVariant::Secondary)
                                    .small()
                                    .child("Binary hex preview"),
                            )
                        })
                        .when(body.truncated, |r| {
                            r.child(
                                Tag::new()
                                    .with_variant(TagVariant::Warning)
                                    .small()
                                    .child(format!(
                                        "Truncated at {} (wire {})",
                                        format_bytes(body.decoded_bytes),
                                        format_bytes(body.wire_bytes)
                                    )),
                            )
                        }),
                )
            })
            .child(div().flex_1().min_h_0().w_full().child(Editor::new(editor).h_full()))
            .into_any_element()
    }

    fn render_settings_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running();
        let cert_path_str = self
            .ca_status
            .as_ref()
            .map(|s| s.cert_path.display().to_string())
            .unwrap_or_else(|| "Unavailable".to_string());
        let fp_str = self
            .ca_status
            .as_ref()
            .map(|s| s.sha256_fingerprint.clone())
            .unwrap_or_default();
        let trusted = self.ca_status.as_ref().is_some_and(|s| s.trusted_in_os);
        let env_snippets = self
            .ca
            .as_ref()
            .map(|ca| ca.env_var_snippets(&self.config.bind_host, self.config.port))
            .unwrap_or_default();

        v_flex()
            .size_full()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_4()
            .gap_4()
            // Proxy Server Config Card
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("HTTP / HTTPS Proxy Listener"),
                            )
                            .child(
                                Button::new("proxy-save-settings-btn")
                                    .primary()
                                    .xsmall()
                                    .icon(LucideIcon::Save)
                                    .label(crate::i18n::t("save"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_settings(true, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_end()
                            .child(
                                v_flex()
                                    .w(px(200.))
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Bind Host"),
                                    )
                                    .child(Input::new(&self.host_input).small().disabled(running)),
                            )
                            .child(
                                v_flex()
                                    .w(px(120.))
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Port"),
                                    )
                                    .child(Input::new(&self.port_input).small().disabled(running)),
                            )
                            .child(
                                v_flex()
                                    .w(px(150.))
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Max Body Capture (MB)"),
                                    )
                                    .child(Input::new(&self.max_body_mb_input).small()),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .pt_1()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(div().text_xs().font_medium().child("Verify Upstream TLS Certificates"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Turn off when debugging staging backends with self-signed certificates."),
                                    ),
                            )
                            .child(
                                Switch::new("proxy-verify-upstream-tls")
                                    .checked(self.config.verify_upstream_tls)
                                    .on_change(cx.listener(|this, next: &bool, _, cx| {
                                        this.config.verify_upstream_tls = *next;
                                        let _ = this.config.save(&this.proxy_dir);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(div().text_xs().font_medium().child("Auto-enable System Proxy on Start"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("Automatically routes OS HTTP/HTTPS traffic through Testrix and restores it on stop or exit."),
                                    ),
                            )
                            .child(
                                Switch::new("proxy-auto-sys-toggle")
                                    .checked(self.config.auto_system_proxy)
                                    .on_change(cx.listener(|this, next: &bool, _, cx| {
                                        this.config.auto_system_proxy = *next;
                                        let _ = this.config.save(&this.proxy_dir);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Root CA Certificate Card
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .child("Root CA Certificate (HTTPS MITM)"),
                                    )
                                    .child(
                                        Tag::new()
                                            .with_variant(if trusted {
                                                TagVariant::Success
                                            } else {
                                                TagVariant::Warning
                                            })
                                            .small()
                                            .child(if trusted {
                                                crate::i18n::t("proxy_ca_trusted")
                                            } else {
                                                crate::i18n::t("proxy_ca_untrusted")
                                            }),
                                    ),
                            )
                            .child(
                                Button::new("proxy-check-ca-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .label("Recheck")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_ca_status(cx);
                                    })),
                            ),
                    )
                    .when_some(self.ca_error.clone(), |col, err| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(err),
                        )
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .text_xs()
                            .child(format!("PEM Path: {cert_path_str}"))
                            .when(!fp_str.is_empty(), |c| {
                                c.child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!("SHA-256: {fp_str}")),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("proxy-install-ca-btn")
                                    .primary()
                                    .xsmall()
                                    .flex_none()
                                    .icon(LucideIcon::ShieldCheck)
                                    .label("Install to OS Trust Store")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.install_ca(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("proxy-export-ca-btn")
                                    .outline()
                                    .xsmall()
                                    .icon(LucideIcon::Download)
                                    .label("Export CA (.pem)...")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.prompt_export_ca(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("proxy-remove-ca-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .label("Remove from OS")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.remove_ca(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("proxy-regen-ca-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(LucideIcon::KeyRound)
                                    .label("Regenerate CA")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.regenerate_ca(cx);
                                    })),
                            ),
                    )
                    .when(!env_snippets.is_empty(), |col| {
                        col.child(
                            v_flex()
                                .pt_2()
                                .gap_1p5()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .child("CLI / Runtime CA Snippets (for tools ignoring OS trust store)"),
                                )
                                .children(env_snippets.into_iter().enumerate().map(|(ix, (label, cmd))| {
                                    let cmd_copy = cmd.clone();
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .p_1p5()
                                        .rounded(px(5.))
                                        .bg(cx.theme().background)
                                        .border_1()
                                        .border_color(cx.theme().border.opacity(0.6))
                                        .child(
                                            div()
                                                .w(px(190.))
                                                .flex_none()
                                                .text_xs()
                                                .font_medium()
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .truncate()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(cmd),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!("proxy-copy-env-{ix}")))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Copy)
                                                .on_click(cx.listener(move |_, _, window, cx| {
                                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                                        cmd_copy.clone(),
                                                    ));
                                                    window.push_notification(
                                                        format!("Copied {label} command."),
                                                        cx,
                                                    );
                                                })),
                                        )
                                })),
                        )
                    }),
            )
            // Bypass Rules Card
            .child(
                v_flex()
                    .p_4()
                    .gap_2p5()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .child("Bypass Rules (TCP Passthrough)"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("One rule per line: exact host, *.domain.com, .domain.com, host:port, or CIDR (192.168.0.0/16). Updates apply live."),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        Button::new("proxy-reset-bypass-btn")
                                            .ghost()
                                            .xsmall()
                                            .label("Reset Defaults")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.reset_bypass_defaults(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("proxy-save-bypass-btn")
                                            .primary()
                                            .xsmall()
                                            .icon(LucideIcon::Save)
                                            .label("Apply Rules")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_settings(true, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(Textarea::new(&self.bypass_textarea)),
            )
    }
}

impl Render for ProxyTabView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("proxy-tab-root")
            .test_support()
            .size_full()
            .min_h_0()
            .bg(cx.theme().background)
            .child(self.render_top_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(match self.view_mode {
                        ProxyViewMode::Traffic => self.render_traffic_view(cx).into_any_element(),
                        ProxyViewMode::Settings => self.render_settings_view(cx).into_any_element(),
                    }),
            )
    }
}
