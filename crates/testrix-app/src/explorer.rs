use std::collections::{HashMap, HashSet};

use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    KeyDownEvent, MouseButton, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window,
    assets::IconName as LucideIcon,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputEvent, InputState},
        list::ListItem,
        menu::{DropdownMenu as _, PopupMenuItem},
        tree::{TreeEvent, TreeItem, TreeState, tree},
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use testrix_core::{
    ExplorerNode, FilteredFolder, FilteredProject, HttpMethod, HttpRequestDoc, RequestNode,
    WorkspaceTree, filter_workspace,
};

use crate::theme_helpers::method_badge;

#[derive(Debug, Clone)]
pub(crate) enum ExplorerEvent {
    OpenNode(ExplorerNode),
    NewRequestIn {
        project_id: String,
        folder_id: Option<String>,
    },
    NewFolderIn {
        project_id: String,
        parent_folder_id: Option<String>,
    },
    NewProject,
    DuplicateRequest {
        project_id: String,
        request_id: String,
    },
    DeleteRequest {
        project_id: String,
        request_id: String,
    },
    DeleteFolder {
        project_id: String,
        folder_id: String,
    },
    DeleteProject {
        project_id: String,
    },
    RenameNode {
        node: ExplorerNode,
        new_name: String,
    },
    ImportOpenApi,
    ImportPostmanZip,
    ImportApifox,
    ExportOpenApi {
        project_id: String,
    },
    MoveRequest {
        source_project_id: String,
        request_id: String,
        target_project_id: String,
        target_folder_id: Option<String>,
        target_request_id: Option<String>,
    },
    MoveFolder {
        source_project_id: String,
        folder_id: String,
        target_project_id: String,
        target_folder_id: Option<String>,
    },
    CreateRequestFromDoc {
        target_project_id: String,
        target_folder_id: Option<String>,
        doc: HttpRequestDoc,
    },
    ExpandedStateChanged(Vec<String>),
    ReloadWorkspace,
    ToggleSync,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DragSourceKind {
    Explorer,
    History,
    Set { set_id: String, item_id: String },
}

#[derive(Clone)]
pub(crate) struct DraggedRequest {
    pub source: DragSourceKind,
    pub project_id: Option<String>,
    pub request_id: Option<String>,
    pub name: String,
    pub method: HttpMethod,
    pub url: String,
    pub snapshot_doc: Option<HttpRequestDoc>,
}

#[derive(Clone)]
pub(crate) struct DraggedFolder {
    pub project_id: String,
    pub folder_id: String,
    pub name: String,
}

pub(crate) struct DragPreview(pub String);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2p5()
            .py_1()
            .rounded(cx.theme().radius)
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().primary)
            .text_xs()
            .font_medium()
            .text_color(cx.theme().popover_foreground)
            .shadow_md()
            .child(self.0.clone())
    }
}

#[derive(Debug, Clone)]
enum NodeMeta {
    Project {
        project_id: String,
        name: String,
        has_auth: bool,
        request_count: usize,
        has_children: bool,
    },
    Folder {
        project_id: String,
        folder_id: String,
        name: String,
        has_auth: bool,
        has_children: bool,
    },
    Request {
        project_id: String,
        folder_id: Option<String>,
        request_id: String,
        name: String,
        method: HttpMethod,
    },
}

/// Right-hand Project and HTTP Request Explorer with live quick search.
pub(crate) struct ExplorerPanel {
    search_input: Entity<InputState>,
    rename_input: Entity<InputState>,
    renaming_node: Option<ExplorerNode>,
    tree_state: Entity<TreeState>,
    search_query: String,
    expanded_ids: HashSet<String>,
    meta: HashMap<String, NodeMeta>,
    dirty_keys: HashSet<String>,
    sync_enabled: bool,
    synced_tree_id: Option<String>,
    workspace_snapshot: WorkspaceTree,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ExplorerEvent> for ExplorerPanel {}

impl ExplorerPanel {
    pub(crate) fn refresh_i18n(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |state, cx| {
            state.set_placeholder(crate::i18n::t("explorer_search_placeholder"), window, cx);
        });
        cx.notify();
    }

    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("explorer_search_placeholder"))
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx));
        let tree_state = cx.new(|cx| TreeState::new(cx));

        let search_sub = cx.subscribe(&search_input, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_query = state.read(cx).value().to_string();
                this.rebuild_tree(cx);
            }
        });

        let rename_sub = cx.subscribe_in(&rename_input, window, |this, _, event: &InputEvent, _, cx| {
            match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_inline_rename(cx);
                }
                _ => {}
            }
        });

        let tree_sub = cx.subscribe(&tree_state, |this, _, event: &TreeEvent, cx| {
            match event {
                TreeEvent::Expanded(id) => {
                    this.expanded_ids.insert(id.to_string());
                }
                TreeEvent::Collapsed(id) => {
                    this.expanded_ids.remove(id.as_ref());
                }
            }
            cx.emit(ExplorerEvent::ExpandedStateChanged(
                this.sorted_expanded_ids(),
            ));
            cx.notify();
        });

        Self {
            search_input,
            rename_input,
            renaming_node: None,
            tree_state,
            search_query: String::new(),
            expanded_ids: HashSet::new(),
            meta: HashMap::new(),
            dirty_keys: HashSet::new(),
            sync_enabled: false,
            synced_tree_id: None,
            workspace_snapshot: WorkspaceTree::default(),
            _subscriptions: vec![search_sub, rename_sub, tree_sub],
        }
    }

    fn start_inline_rename(
        &mut self,
        node: ExplorerNode,
        current_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.renaming_node = Some(node);
        let value = current_name.to_string();
        self.rename_input.update(cx, |input, cx| {
            input.set_value(value, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn commit_inline_rename(&mut self, cx: &mut Context<Self>) {
        let Some(node) = self.renaming_node.take() else {
            return;
        };
        let new_name = self.rename_input.read(cx).value().trim().to_string();
        if !new_name.is_empty() {
            cx.emit(ExplorerEvent::RenameNode { node, new_name });
        }
        cx.notify();
    }

    fn cancel_inline_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming_node.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    pub(crate) fn set_dirty_keys(&mut self, dirty_keys: HashSet<String>, cx: &mut Context<Self>) {
        self.dirty_keys = dirty_keys;
        cx.notify();
    }

    pub(crate) fn set_expanded_ids(&mut self, ids: Vec<String>) {
        self.expanded_ids = ids.into_iter().collect();
    }

    fn sorted_expanded_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.expanded_ids.iter().cloned().collect();
        ids.sort();
        ids
    }

    pub(crate) fn set_workspace(&mut self, workspace: WorkspaceTree, cx: &mut Context<Self>) {
        self.workspace_snapshot = workspace;
        self.rebuild_tree(cx);
    }

    pub(crate) fn set_sync_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.sync_enabled != enabled {
            self.sync_enabled = enabled;
            if !enabled {
                self.synced_tree_id = None;
            }
            cx.notify();
        }
    }

    pub(crate) fn reveal_and_select(&mut self, tree_id: &str, cx: &mut Context<Self>) {
        self.synced_tree_id = Some(tree_id.to_string());

        let mut expanded_changed = false;
        if let Some(req_id) = tree_id.strip_prefix("req:") {
            if let Some((project, ancestors, _)) = self.workspace_snapshot.find_request(req_id) {
                expanded_changed |= self
                    .expanded_ids
                    .insert(format!("proj:{}", project.doc.id));
                for folder in ancestors {
                    expanded_changed |= self
                        .expanded_ids
                        .insert(format!("fld:{}", folder.doc.id));
                }
            }
        } else if let Some(fld_id) = tree_id.strip_prefix("fld:") {
            if let Some((project, chain)) = self.workspace_snapshot.find_folder(fld_id) {
                expanded_changed |= self
                    .expanded_ids
                    .insert(format!("proj:{}", project.doc.id));
                for folder in chain.iter().take(chain.len().saturating_sub(1)) {
                    expanded_changed |= self
                        .expanded_ids
                        .insert(format!("fld:{}", folder.doc.id));
                }
            }
        }

        if expanded_changed {
            cx.emit(ExplorerEvent::ExpandedStateChanged(
                self.sorted_expanded_ids(),
            ));
            self.rebuild_tree(cx);
        }

        let id: SharedString = tree_id.to_string().into();
        self.tree_state.update(cx, |state, cx| {
            state.reveal_item(&id, gpui_kit::ScrollStrategy::Nearest, cx);
            if let Some(ix) = state.index_of(&id) {
                state.set_selected_index(Some(ix), cx);
            }
        });
        cx.notify();
    }

    fn toggle_expand(&mut self, tree_id: &str, cx: &mut Context<Self>) {
        if self.expanded_ids.contains(tree_id) {
            self.expanded_ids.remove(tree_id);
        } else {
            self.expanded_ids.insert(tree_id.to_string());
        }
        cx.emit(ExplorerEvent::ExpandedStateChanged(
            self.sorted_expanded_ids(),
        ));
        self.rebuild_tree(cx);
    }

    fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        self.meta.clear();
        let force_expand = !self.search_query.trim().is_empty();
        let filtered = filter_workspace(&self.workspace_snapshot, &self.search_query);

        let items: Vec<TreeItem> = filtered
            .into_iter()
            .map(|fp| build_project_item(&mut self.meta, &self.expanded_ids, fp, force_expand))
            .collect();

        let synced_id = if self.sync_enabled {
            self.synced_tree_id.clone().map(SharedString::from)
        } else {
            None
        };
        self.tree_state.update(cx, |state, cx| {
            state.set_items(items, cx);
            if let Some(ref id) = synced_id
                && let Some(ix) = state.index_of(id)
            {
                state.set_selected_index(Some(ix), cx);
            }
        });
        cx.notify();
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.search_query.clear();
        self.rebuild_tree(cx);
    }
}

impl ExplorerPanel {
    pub(crate) fn total_requests(&self) -> usize {
        self.workspace_snapshot.total_request_count()
    }

    pub(crate) fn render_header_actions(
        &self,
        id_suffix: &str,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let view = cx.entity();
        h_flex()
            .gap_0p5()
            .child(
                Button::new(SharedString::from(format!("explorer-new-project-{id_suffix}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .tooltip(crate::i18n::t("new_project"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(ExplorerEvent::NewProject);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("explorer-import-menu-{id_suffix}")))
                    .ghost()
                    .xsmall()
                    .icon(LucideIcon::Upload)
                    .tooltip(crate::i18n::t("import_menu"))
                    .dropdown_menu(move |menu, _, _| {
                        let v1 = view.clone();
                        let v2 = view.clone();
                        let v3 = view.clone();
                        menu.item(
                            PopupMenuItem::new(crate::i18n::t("import_openapi"))
                                .icon(LucideIcon::FileUp)
                                .on_click(move |_, _, cx| {
                                    v1.update(cx, |_, cx| {
                                        cx.emit(ExplorerEvent::ImportOpenApi);
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new(crate::i18n::t("import_postman_zip"))
                                .icon(LucideIcon::FolderArchive)
                                .on_click(move |_, _, cx| {
                                    v2.update(cx, |_, cx| {
                                        cx.emit(ExplorerEvent::ImportPostmanZip);
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new(crate::i18n::t("import_apifox"))
                                .icon(LucideIcon::Braces)
                                .on_click(move |_, _, cx| {
                                    v3.update(cx, |_, cx| {
                                        cx.emit(ExplorerEvent::ImportApifox);
                                    });
                                }),
                        )
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("explorer-sync-{id_suffix}")))
                    .xsmall()
                    .when(self.sync_enabled, |b| b.primary())
                    .when(!self.sync_enabled, |b| b.ghost())
                    .icon(LucideIcon::ArrowLeftRight)
                    .tooltip(if self.sync_enabled {
                        "Sync with active tab (On)"
                    } else {
                        "Sync with active tab (Off)"
                    })
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(ExplorerEvent::ToggleSync);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("explorer-reload-{id_suffix}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip(crate::i18n::t("reload_disk"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(ExplorerEvent::ReloadWorkspace);
                    })),
            )
            .into_any_element()
    }
}

impl Render for ExplorerPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let search_active = !self.search_query.trim().is_empty();
        let has_tree_items = self.tree_state.read(cx).entry(0).is_some();

        v_flex()
            .id("right-explorer-panel")
            .test_support()
            .size_full()
            .min_h_0()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            // Quick search field
            .child(
                div()
                    .w_full()
                    .px_2p5()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().sidebar_border)
                    .child(
                        Input::new(&self.search_input)
                            .id("explorer-quick-search")
                            .aria_label("Quick search explorer")
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small()),
                    ),
            )
            // Tree or empty search state
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .size_full()
                    .p_1p5()
                    .when(!has_tree_items && search_active, |this| {
                        this.child(
                            v_flex()
                                .w_full()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .py_8()
                                .px_3()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!("No matches for \"{}\"", self.search_query)),
                                )
                                .child(
                                    Button::new("explorer-clear-search")
                                        .outline()
                                        .xsmall()
                                        .label("Clear search")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.clear_search(window, cx);
                                        })),
                                ),
                        )
                    })
                    .when(has_tree_items || !search_active, |this| {
                        this.child(
                            tree(&self.tree_state, {
                                let view = view.clone();
                                move |_ix, entry, selected, _window, cx| {
                                    let tree_id = entry.item().id.clone();
                                    let depth = entry.depth();
                                    let is_expanded = entry.is_expanded();
                                    let meta = view.read(cx).meta.get(tree_id.as_ref()).cloned();
                                    let is_dirty =
                                        view.read(cx).dirty_keys.contains(tree_id.as_ref());

                                    render_tree_row(
                                        &view,
                                        tree_id,
                                        depth,
                                        is_expanded,
                                        selected,
                                        is_dirty,
                                        meta,
                                        cx,
                                    )
                                }
                            })
                            .size_full()
                            .context_menu({
                                let view = view.clone();
                                move |_ix, entry, menu, _window, cx| {
                                    let tree_id = entry.item().id.to_string();
                                    let meta = view.read(cx).meta.get(&tree_id).cloned();
                                    build_context_menu(&view, meta, menu)
                                }
                            }),
                        )
                    }),
            )
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tree_row(
    view: &Entity<ExplorerPanel>,
    tree_id: SharedString,
    depth: usize,
    is_expanded: bool,
    selected: bool,
    is_dirty: bool,
    meta: Option<NodeMeta>,
    cx: &mut App,
) -> ListItem {
    let indent = px(12.) * depth as f32 + px(6.);
    let row_id = SharedString::from(format!("tree-row-{tree_id}"));
    let drag_meta = meta.clone();
    let (renaming_matches, rename_input) = {
        let panel = view.read(cx);
        let matches = match (&panel.renaming_node, &meta) {
            (Some(ExplorerNode::Project { project_id: r_pid }), Some(NodeMeta::Project { project_id, .. })) => {
                r_pid == project_id
            }
            (Some(ExplorerNode::Folder { folder_id: r_fid, .. }), Some(NodeMeta::Folder { folder_id, .. })) => {
                r_fid == folder_id
            }
            (Some(ExplorerNode::Request { request_id: r_rid, .. }), Some(NodeMeta::Request { request_id, .. })) => {
                r_rid == request_id
            }
            _ => false,
        };
        (matches, panel.rename_input.clone())
    };
    let render_inline_rename = |view: &Entity<ExplorerPanel>, input: &Entity<InputState>| {
        let view_esc = view.clone();
        div()
            .flex_1()
            .min_w_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(move |event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    view_esc.update(cx, |panel, cx| panel.cancel_inline_rename(cx));
                }
            })
            .child(Input::new(input).xsmall().cleanable(false))
            .into_any_element()
    };

    let (a11y_label, content, click_action) = match meta {
        Some(NodeMeta::Project {
            project_id,
            name,
            has_auth,
            request_count,
            has_children,
        }) => {
            let chevron = if has_children {
                if is_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                }
            } else {
                IconName::Dash
            };
            let tid_for_toggle = tree_id.clone();
            let view_toggle = view.clone();
            let pid_props = project_id.clone();
            let view_props = view.clone();

            let row = h_flex()
                .w_full()
                .gap_1p5()
                .items_center()
                .child(
                    Button::new(SharedString::from(format!("chev-{tree_id}")))
                        .ghost()
                        .xsmall()
                        .icon(chevron)
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_toggle.update(cx, |panel, cx| {
                                panel.toggle_expand(&tid_for_toggle, cx);
                            });
                        }),
                )
                .child(
                    Icon::new(LucideIcon::Boxes)
                        .small()
                        .text_color(cx.theme().primary),
                )
                .child(if renaming_matches {
                    render_inline_rename(view, &rename_input)
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_semibold()
                        .child(name.clone())
                        .into_any_element()
                })
                .when(has_auth, |r| {
                    r.child(
                        Icon::new(LucideIcon::ShieldCheck)
                            .xsmall()
                            .text_color(cx.theme().info),
                    )
                })
                .when(is_dirty, |r| {
                    r.child(
                        div()
                            .size(px(6.))
                            .rounded(cx.theme().radius_full())
                            .bg(cx.theme().warning),
                    )
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(request_count.to_string()),
                )
                .child(
                    Button::new(SharedString::from(format!("proj-props-btn-{tree_id}")))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(LucideIcon::SlidersHorizontal))
                        .tooltip(crate::i18n::t("project_settings_menu"))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let pid = pid_props.clone();
                            view_props.update(cx, |_, cx| {
                                cx.emit(ExplorerEvent::OpenNode(ExplorerNode::Project {
                                    project_id: pid,
                                }));
                            });
                        }),
                );

            (
                SharedString::from(name),
                row.into_any_element(),
                None,
            )
        }
        Some(NodeMeta::Folder {
            project_id,
            folder_id,
            name,
            has_auth,
            has_children,
        }) => {
            let chevron = if has_children {
                if is_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                }
            } else {
                IconName::ChevronRight
            };
            let folder_icon = if has_auth {
                LucideIcon::FolderKey
            } else if is_expanded {
                LucideIcon::FolderOpen
            } else {
                LucideIcon::Folder
            };
            let tid_for_toggle = tree_id.clone();
            let view_toggle = view.clone();
            let pid_props = project_id.clone();
            let fid_props = folder_id.clone();
            let view_props = view.clone();

            let row = h_flex()
                .w_full()
                .gap_1p5()
                .items_center()
                .child(
                    Button::new(SharedString::from(format!("chev-{tree_id}")))
                        .ghost()
                        .xsmall()
                        .icon(chevron)
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_toggle.update(cx, |panel, cx| {
                                panel.toggle_expand(&tid_for_toggle, cx);
                            });
                        }),
                )
                .child(Icon::new(folder_icon).small().text_color(if has_auth {
                    cx.theme().info
                } else {
                    cx.theme().muted_foreground
                }))
                .child(if renaming_matches {
                    render_inline_rename(view, &rename_input)
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_medium()
                        .child(name.clone())
                        .into_any_element()
                })
                .when(is_dirty, |r| {
                    r.child(
                        div()
                            .size(px(6.))
                            .rounded(cx.theme().radius_full())
                            .bg(cx.theme().warning),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("fld-props-btn-{tree_id}")))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(LucideIcon::SlidersHorizontal))
                        .tooltip(crate::i18n::t("folder_settings_menu"))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let pid = pid_props.clone();
                            let fid = fid_props.clone();
                            view_props.update(cx, |_, cx| {
                                cx.emit(ExplorerEvent::OpenNode(ExplorerNode::Folder {
                                    project_id: pid,
                                    folder_id: fid,
                                }));
                            });
                        }),
                );

            (
                SharedString::from(name),
                row.into_any_element(),
                None,
            )
        }
        Some(NodeMeta::Request {
            project_id,
            folder_id: _,
            request_id,
            name,
            method,
        }) => {
            let row = h_flex()
                .w_full()
                .gap_1p5()
                .items_center()
                .pl_4()
                .child(method_badge(method, true))
                .child(if renaming_matches {
                    render_inline_rename(view, &rename_input)
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .when(selected, |d| d.font_medium())
                        .child(name.clone())
                        .into_any_element()
                })
                .when(is_dirty, |r| {
                    r.child(
                        div()
                            .size(px(6.))
                            .rounded(cx.theme().radius_full())
                            .bg(cx.theme().warning),
                    )
                });

            (
                SharedString::from(format!("{} {}", method.as_str(), name)),
                row.into_any_element(),
                Some(ExplorerNode::Request {
                    project_id,
                    request_id,
                }),
            )
        }
        None => (
            tree_id.clone(),
            div().child(tree_id).into_any_element(),
            None,
        ),
    };

    let view_click = view.clone();
    let view_drop = view.clone();
    let item = ListItem::new(row_id)
        .w_full()
        .rounded(cx.theme().radius)
        .px_1p5()
        .py_0p5()
        .pl(indent)
        .accessibility_label(a11y_label)
        .selected(selected)
        .child(content)
        .when_some(
            if renaming_matches { None } else { click_action },
            |item, node| {
                item.on_click(move |_, _, cx| {
                    view_click.update(cx, |_, cx| {
                        cx.emit(ExplorerEvent::OpenNode(node.clone()));
                    });
                })
            },
        );

    if renaming_matches {
        return item;
    }

    match drag_meta {
        Some(NodeMeta::Request {
            project_id,
            folder_id,
            request_id,
            name,
            method,
        }) => {
            let target_pid = project_id.clone();
            let target_fid = folder_id.clone();
            let target_rid = request_id.clone();
            let view_drop_req = view_drop.clone();
            item.on_drag(
                DraggedRequest {
                    source: DragSourceKind::Explorer,
                    project_id: Some(project_id),
                    request_id: Some(request_id),
                    name,
                    method,
                    url: String::new(),
                    snapshot_doc: None,
                },
                |drag, _, _, cx| cx.new(|_| DragPreview(drag.name.clone())),
            )
            .drag_over::<DraggedRequest>(|style, _, _, cx| {
                style
                    .bg(cx.theme().accent.opacity(0.45))
                    .border_1()
                    .border_color(cx.theme().primary)
            })
            .on_drop(move |drag: &DraggedRequest, _, cx| {
                if drag.source == DragSourceKind::Explorer
                    && drag.request_id.as_deref() == Some(target_rid.as_str())
                {
                    return;
                }
                let target_pid = target_pid.clone();
                let target_fid = target_fid.clone();
                let target_rid = target_rid.clone();
                view_drop_req.update(cx, |_, cx| {
                    emit_drop_into_explorer(
                        drag,
                        target_pid,
                        target_fid,
                        Some(target_rid),
                        cx,
                    );
                });
            })
        }
        Some(NodeMeta::Project { project_id, .. }) => {
            let target_tree_id = format!("proj:{project_id}");
            let target_tid_fld = target_tree_id.clone();
            let target_pid_fld = project_id.clone();
            let view_drop_fld = view_drop.clone();
            item.drag_over::<DraggedRequest>(|style, _, _, cx| {
                style
                    .bg(cx.theme().accent)
                    .border_1()
                    .border_color(cx.theme().primary)
            })
            .on_drop(move |drag: &DraggedRequest, _, cx| {
                let target_tid = target_tree_id.clone();
                let target_pid = project_id.clone();
                view_drop.update(cx, |panel, cx| {
                    panel.expanded_ids.insert(target_tid);
                    cx.emit(ExplorerEvent::ExpandedStateChanged(
                        panel.sorted_expanded_ids(),
                    ));
                    emit_drop_into_explorer(drag, target_pid, None, None, cx);
                });
            })
            .drag_over::<DraggedFolder>(|style, _, _, cx| {
                style
                    .bg(cx.theme().accent)
                    .border_1()
                    .border_color(cx.theme().primary)
            })
            .on_drop(move |drag: &DraggedFolder, _, cx| {
                let target_tid = target_tid_fld.clone();
                let target_pid = target_pid_fld.clone();
                view_drop_fld.update(cx, |panel, cx| {
                    panel.expanded_ids.insert(target_tid);
                    cx.emit(ExplorerEvent::ExpandedStateChanged(
                        panel.sorted_expanded_ids(),
                    ));
                    cx.emit(ExplorerEvent::MoveFolder {
                        source_project_id: drag.project_id.clone(),
                        folder_id: drag.folder_id.clone(),
                        target_project_id: target_pid,
                        target_folder_id: None,
                    });
                });
            })
        }
        Some(NodeMeta::Folder {
            project_id,
            folder_id,
            name,
            ..
        }) => {
            let target_tree_id = format!("fld:{folder_id}");
            let target_tid_fld = target_tree_id.clone();
            let target_pid_fld = project_id.clone();
            let target_fid_fld = folder_id.clone();
            let view_drop_fld = view_drop.clone();
            item.on_drag(
                DraggedFolder {
                    project_id: project_id.clone(),
                    folder_id: folder_id.clone(),
                    name,
                },
                |drag, _, _, cx| cx.new(|_| DragPreview(drag.name.clone())),
            )
            .drag_over::<DraggedRequest>(|style, _, _, cx| {
                style
                    .bg(cx.theme().accent)
                    .border_1()
                    .border_color(cx.theme().primary)
            })
            .on_drop(move |drag: &DraggedRequest, _, cx| {
                let target_tid = target_tree_id.clone();
                let target_pid = project_id.clone();
                let target_fid = folder_id.clone();
                view_drop.update(cx, |panel, cx| {
                    panel.expanded_ids.insert(target_tid);
                    cx.emit(ExplorerEvent::ExpandedStateChanged(
                        panel.sorted_expanded_ids(),
                    ));
                    emit_drop_into_explorer(drag, target_pid, Some(target_fid), None, cx);
                });
            })
            .drag_over::<DraggedFolder>(|style, _, _, cx| {
                style
                    .bg(cx.theme().accent)
                    .border_1()
                    .border_color(cx.theme().primary)
            })
            .on_drop(move |drag: &DraggedFolder, _, cx| {
                if drag.folder_id == target_fid_fld {
                    return;
                }
                let target_tid = target_tid_fld.clone();
                let target_pid = target_pid_fld.clone();
                let target_fid = target_fid_fld.clone();
                view_drop_fld.update(cx, |panel, cx| {
                    panel.expanded_ids.insert(target_tid);
                    cx.emit(ExplorerEvent::ExpandedStateChanged(
                        panel.sorted_expanded_ids(),
                    ));
                    cx.emit(ExplorerEvent::MoveFolder {
                        source_project_id: drag.project_id.clone(),
                        folder_id: drag.folder_id.clone(),
                        target_project_id: target_pid,
                        target_folder_id: Some(target_fid),
                    });
                });
            })
        }
        None => item,
    }
}

fn emit_drop_into_explorer(
    drag: &DraggedRequest,
    target_project_id: String,
    target_folder_id: Option<String>,
    target_request_id: Option<String>,
    cx: &mut Context<ExplorerPanel>,
) {
    match drag.source {
        DragSourceKind::History => {
            if let Some(doc) = drag.snapshot_doc.clone() {
                cx.emit(ExplorerEvent::CreateRequestFromDoc {
                    target_project_id,
                    target_folder_id,
                    doc,
                });
            }
        }
        DragSourceKind::Explorer | DragSourceKind::Set { .. } => {
            if let (Some(source_project_id), Some(request_id)) =
                (drag.project_id.clone(), drag.request_id.clone())
            {
                cx.emit(ExplorerEvent::MoveRequest {
                    source_project_id,
                    request_id,
                    target_project_id,
                    target_folder_id,
                    target_request_id,
                });
            }
        }
    }
}

fn build_context_menu(
    view: &Entity<ExplorerPanel>,
    meta: Option<NodeMeta>,
    menu: gpui_kit::component::menu::PopupMenu,
) -> gpui_kit::component::menu::PopupMenu {
    let Some(meta) = meta else {
        return menu;
    };

    match meta {
        NodeMeta::Project {
            project_id, name, ..
        } => {
            let v1 = view.clone();
            let v2 = view.clone();
            let v3 = view.clone();
            let v4 = view.clone();
            let v5 = view.clone();
            let v_ren = view.clone();
            let v_exp = view.clone();
            let p1 = project_id.clone();
            let p2 = project_id.clone();
            let p3 = project_id.clone();
            let p_ren = project_id.clone();
            let n_ren = name;
            let p_exp = project_id.clone();
            let p4 = project_id;
            menu.item(
                PopupMenuItem::new("Properties")
                    .icon(LucideIcon::SlidersHorizontal)
                    .on_click(move |_, _, cx| {
                        v3.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::OpenNode(ExplorerNode::Project {
                                project_id: p3.clone(),
                            }));
                        });
                    }),
            )
            .item(
                PopupMenuItem::new("Rename")
                    .icon(LucideIcon::Pencil)
                    .on_click(move |_, window, cx| {
                        let pid = p_ren.clone();
                        let current = n_ren.clone();
                        v_ren.update(cx, |panel, cx| {
                            panel.start_inline_rename(
                                ExplorerNode::Project { project_id: pid },
                                &current,
                                window,
                                cx,
                            );
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(crate::i18n::t("new_request"))
                    .icon(LucideIcon::FilePlus)
                    .on_click(move |_, _, cx| {
                        v1.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::NewRequestIn {
                                project_id: p1.clone(),
                                folder_id: None,
                            });
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(crate::i18n::t("new_folder"))
                    .icon(LucideIcon::FolderPlus)
                    .on_click(move |_, _, cx| {
                        v2.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::NewFolderIn {
                                project_id: p2.clone(),
                                parent_folder_id: None,
                            });
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("Reload from Disk")
                    .icon(IconName::RefreshCw)
                    .on_click(move |_, _, cx| {
                        v4.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::ReloadWorkspace);
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(crate::i18n::t("export_openapi"))
                    .icon(LucideIcon::Download)
                    .on_click(move |_, _, cx| {
                        v_exp.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::ExportOpenApi {
                                project_id: p_exp.clone(),
                            });
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(crate::i18n::t("delete_project_menu"))
                    .icon(IconName::Delete)
                    .on_click(move |_, _, cx| {
                        v5.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::DeleteProject {
                                project_id: p4.clone(),
                            });
                        });
                    }),
            )
        }
        NodeMeta::Folder {
            project_id,
            folder_id,
            name,
            ..
        } => {
            let v1 = view.clone();
            let v2 = view.clone();
            let v3 = view.clone();
            let v4 = view.clone();
            let v_ren = view.clone();
            let p1 = project_id.clone();
            let f1 = folder_id.clone();
            let p2 = project_id.clone();
            let f2 = folder_id.clone();
            let p3 = project_id.clone();
            let f3 = folder_id.clone();
            let p_ren = project_id.clone();
            let f_ren = folder_id.clone();
            let n_ren = name;
            menu.item(
                PopupMenuItem::new("Properties")
                    .icon(LucideIcon::SlidersHorizontal)
                    .on_click(move |_, _, cx| {
                        v3.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::OpenNode(ExplorerNode::Folder {
                                project_id: p3.clone(),
                                folder_id: f3.clone(),
                            }));
                        });
                    }),
            )
            .item(
                PopupMenuItem::new("Rename")
                    .icon(LucideIcon::Pencil)
                    .on_click(move |_, window, cx| {
                        let pid = p_ren.clone();
                        let fid = f_ren.clone();
                        let current = n_ren.clone();
                        v_ren.update(cx, |panel, cx| {
                            panel.start_inline_rename(
                                ExplorerNode::Folder {
                                    project_id: pid,
                                    folder_id: fid,
                                },
                                &current,
                                window,
                                cx,
                            );
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(crate::i18n::t("new_request"))
                    .icon(LucideIcon::FilePlus)
                    .on_click(move |_, _, cx| {
                        v1.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::NewRequestIn {
                                project_id: p1.clone(),
                                folder_id: Some(f1.clone()),
                            });
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(crate::i18n::t("new_subfolder_menu"))
                    .icon(LucideIcon::FolderPlus)
                    .on_click(move |_, _, cx| {
                        v2.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::NewFolderIn {
                                project_id: p2.clone(),
                                parent_folder_id: Some(f2.clone()),
                            });
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(crate::i18n::t("delete_folder_menu"))
                    .icon(IconName::Delete)
                    .on_click(move |_, _, cx| {
                        v4.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::DeleteFolder {
                                project_id: project_id.clone(),
                                folder_id: folder_id.clone(),
                            });
                        });
                    }),
            )
        }
        NodeMeta::Request {
            project_id,
            request_id,
            name,
            ..
        } => {
            let v1 = view.clone();
            let v2 = view.clone();
            let v3 = view.clone();
            let v_ren = view.clone();
            let p1 = project_id.clone();
            let r1 = request_id.clone();
            let p2 = project_id.clone();
            let r2 = request_id.clone();
            let p_ren = project_id.clone();
            let r_ren = request_id.clone();
            let n_ren = name;
            menu.item(
                PopupMenuItem::new("Open")
                    .icon(LucideIcon::FileCode)
                    .on_click(move |_, _, cx| {
                        v1.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::OpenNode(ExplorerNode::Request {
                                project_id: p1.clone(),
                                request_id: r1.clone(),
                            }));
                        });
                    }),
            )
            .item(
                PopupMenuItem::new("Rename")
                    .icon(LucideIcon::Pencil)
                    .on_click(move |_, window, cx| {
                        let pid = p_ren.clone();
                        let rid = r_ren.clone();
                        let current = n_ren.clone();
                        v_ren.update(cx, |panel, cx| {
                            panel.start_inline_rename(
                                ExplorerNode::Request {
                                    project_id: pid,
                                    request_id: rid,
                                },
                                &current,
                                window,
                                cx,
                            );
                        });
                    }),
            )
            .item(
                PopupMenuItem::new("Duplicate")
                    .icon(IconName::Copy)
                    .on_click(move |_, _, cx| {
                        v2.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::DuplicateRequest {
                                project_id: p2.clone(),
                                request_id: r2.clone(),
                            });
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("Delete Request…")
                    .icon(IconName::Delete)
                    .on_click(move |_, _, cx| {
                        v3.update(cx, |_, cx| {
                            cx.emit(ExplorerEvent::DeleteRequest {
                                project_id: project_id.clone(),
                                request_id: request_id.clone(),
                            });
                        });
                    }),
            )
        }
    }
}

fn build_project_item(
    meta: &mut HashMap<String, NodeMeta>,
    expanded_ids: &HashSet<String>,
    fp: FilteredProject<'_>,
    force_expand: bool,
) -> TreeItem {
    let proj = fp.project;
    let tree_id = format!("proj:{}", proj.doc.id);
    let has_children = !fp.folders.is_empty() || !fp.requests.is_empty();
    let expanded = force_expand || expanded_ids.contains(&tree_id);

    meta.insert(
        tree_id.clone(),
        NodeMeta::Project {
            project_id: proj.doc.id.clone(),
            name: proj.doc.name.clone(),
            has_auth: !matches!(
                proj.doc.auth,
                testrix_core::AuthConfig::None | testrix_core::AuthConfig::Inherit
            ),
            request_count: proj.request_count(),
            has_children,
        },
    );

    let mut children = Vec::with_capacity(fp.folders.len() + fp.requests.len());
    for folder in fp.folders {
        children.push(build_folder_item(
            meta,
            expanded_ids,
            &proj.doc.id,
            folder,
            force_expand,
        ));
    }
    for req in fp.requests {
        children.push(build_request_item(meta, &proj.doc.id, None, req));
    }

    TreeItem::new(tree_id, proj.doc.name.clone())
        .expanded(expanded)
        .children(children)
}

fn build_folder_item(
    meta: &mut HashMap<String, NodeMeta>,
    expanded_ids: &HashSet<String>,
    project_id: &str,
    ff: FilteredFolder<'_>,
    force_expand: bool,
) -> TreeItem {
    let folder = ff.folder;
    let tree_id = format!("fld:{}", folder.doc.id);
    let has_children = !ff.folders.is_empty() || !ff.requests.is_empty();
    let expanded = force_expand || expanded_ids.contains(&tree_id);

    meta.insert(
        tree_id.clone(),
        NodeMeta::Folder {
            project_id: project_id.to_string(),
            folder_id: folder.doc.id.clone(),
            name: folder.doc.name.clone(),
            has_auth: folder.doc.auth.is_explicit(),
            has_children,
        },
    );

    let mut children = Vec::with_capacity(ff.folders.len() + ff.requests.len());
    for sub in ff.folders {
        children.push(build_folder_item(
            meta,
            expanded_ids,
            project_id,
            sub,
            force_expand,
        ));
    }
    for req in ff.requests {
        children.push(build_request_item(
            meta,
            project_id,
            Some(&folder.doc.id),
            req,
        ));
    }

    TreeItem::new(tree_id, folder.doc.name.clone())
        .expanded(expanded)
        .children(children)
}

fn build_request_item(
    meta: &mut HashMap<String, NodeMeta>,
    project_id: &str,
    folder_id: Option<&str>,
    req: &RequestNode,
) -> TreeItem {
    let tree_id = format!("req:{}", req.doc.id);
    meta.insert(
        tree_id.clone(),
        NodeMeta::Request {
            project_id: project_id.to_string(),
            folder_id: folder_id.map(ToString::to_string),
            request_id: req.doc.id.clone(),
            name: req.doc.name.clone(),
            method: req.doc.request.method,
        },
    );
    TreeItem::new(tree_id, req.doc.name.clone())
}
