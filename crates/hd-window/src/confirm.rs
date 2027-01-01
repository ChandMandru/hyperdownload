use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::*;
use rf_ui::input::{Input, InputEvent, InputState, NextField, PreviousField, Textarea};
use rf_ui::scrollbar::{Scrollbar, ScrollbarMode};
use rf_ui::tokens::{self, BORDER, dialog, icon, motion, radius, space, typography as ty};
use rf_ui::{FluentBuilder as _, Icon, IconName as I, h_flex, v_flex};
use serde_json::json;

use crate::add::view::control;
use crate::client::Client;
use crate::downloads::Downloads;
use crate::launch::Page;
use crate::model::{DownloadPrompt, bytes};
use crate::view::button;

#[derive(Clone, Copy, PartialEq)]
enum Start { Now, Queue, Paused }

impl Start {
    fn label(self) -> &'static str {
        match self { Self::Now => "Start now", Self::Queue => "Add to queue", Self::Paused => "Add paused" }
    }
}

fn default_name(prompt: &DownloadPrompt) -> String {
    if let Some(name) = prompt.name.as_deref().filter(|n| !n.trim().is_empty()) {
        return name.to_owned();
    }
    let no_frag = prompt.url.split('#').next().unwrap_or(&prompt.url);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let path = no_query.split_once("://").map_or(no_query, |(_, rest)| rest.split_once('/').map_or("", |(_, p)| p));
    path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("download").to_owned()
}

/// The dialog shown when the browser extension catches a download and `hd-confirm-downloads` is on.
pub struct ConfirmPrompt {
    owner: WeakEntity<Downloads>,
    client: Option<Client>,
    prompt: DownloadPrompt,
    name: Entity<InputState>,
    url: Entity<InputState>,
    folder: Entity<InputState>,
    start: Start,
    by_kind: bool,
    free: Option<u64>,
    disk_due: Instant,
    checking_disk: bool,
    changed: Instant,
    busy: bool,
    committed: bool,
    message: Option<String>,
    scope: FocusHandle,
    first: FocusHandle,
    submit_focus: FocusHandle,
    scroll: ScrollHandle,
    opened: Instant,
}

impl ConfirmPrompt {
    pub(crate) fn new(owner: WeakEntity<Downloads>, prompt: DownloadPrompt, dir: String, limited: bool, by_kind: bool,
        window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name_text = default_name(&prompt);
        let url_text = prompt.url.clone();
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("File name");
            input.set_context_menu_enabled(false);
            input.set_value(name_text, window, cx);
            input
        });
        let url = cx.new(|cx| {
            let mut input = InputState::new(window, cx).rows(2).placeholder("URL");
            input.set_context_menu_enabled(false);
            input.set_value(url_text, window, cx);
            input
        });
        let folder = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Download folder");
            input.set_context_menu_enabled(false);
            input.set_value(dir, window, cx);
            input
        });
        cx.subscribe_in(&name, window, |s, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::Focus | InputEvent::Blur) { cx.notify(); }
            if matches!(event, InputEvent::PressEnter { .. }) { s.submit(window, cx); }
        }).detach();
        cx.subscribe_in(&url, window, |_, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Focus | InputEvent::Blur) { cx.notify(); }
        }).detach();
        cx.subscribe_in(&folder, window, |s, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::Change) { s.rescan(cx); }
            if matches!(event, InputEvent::Focus | InputEvent::Blur) { cx.notify(); }
            if matches!(event, InputEvent::PressEnter { .. }) { s.submit(window, cx); }
        }).detach();
        name.focus_handle(cx).focus(window, cx);
        let dialog = Self {
            owner, client: None, prompt,
            name, url, folder,
            start: if limited { Start::Queue } else { Start::Now },
            by_kind, free: None, disk_due: Instant::now(),
            checking_disk: false, changed: Instant::now(), busy: false, committed: false, message: None,
            scope: cx.focus_handle(), first: cx.focus_handle().tab_stop(true),
            submit_focus: cx.focus_handle().tab_stop(true), scroll: ScrollHandle::new(), opened: Instant::now(),
        };
        cx.on_release(|s, cx| s.dismiss(cx)).detach();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(180)).await;
                if this.update_in(cx, |s, _, cx| s.tick(cx)).is_err() { break; }
            }
        }).detach();
        dialog
    }

    pub fn prompt_id(&self) -> u64 { self.prompt.id }

    fn size(&self) -> u64 { self.prompt.size.unwrap_or(0) }

    fn dismiss(&mut self, cx: &App) {
        if self.committed { return; }
        self.committed = true;
        if let Some(client) = self.client.clone() {
            let id = self.prompt.id;
            cx.background_executor().spawn(async move {
                let _ = client.rpc("hd.dismissPrompt", vec![json!(id)]);
            }).detach();
        }
    }

    fn rescan(&mut self, cx: &mut Context<Self>) {
        self.free = None;
        self.changed = Instant::now();
        self.disk_due = self.changed + Duration::from_millis(300);
        cx.notify();
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.checking_disk || Instant::now() < self.disk_due { return; }
        let Some(client) = self.client.clone() else { return };
        let dir = self.folder.read(cx).value().to_string();
        let changed = self.changed;
        self.checking_disk = true;
        cx.spawn(async move |this, cx| {
            let free = cx.background_spawn(async move {
                client.rpc("hd.disk", vec![json!(dir)]).ok()?["free"].as_u64()
            }).await;
            let _ = this.update(cx, |s, cx| {
                s.checking_disk = false;
                if s.changed == changed {
                    s.free = free;
                    s.disk_due = Instant::now() + Duration::from_secs(10);
                    cx.notify();
                }
            });
        }).detach();
    }

    fn browse(&self, window: &mut Window, cx: &mut Context<Self>) {
        let result = cx.prompt_for_paths(PathPromptOptions {
            files: false, directories: true, multiple: false, prompt: Some("Select folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = result.await else { return };
            let _ = this.update_in(cx, |s, window, cx| {
                if let Some(p) = paths.first() {
                    s.folder.update(cx, |field, cx| field.set_value(p.to_string_lossy().into_owned(), window, cx));
                    s.rescan(cx);
                }
            });
        }).detach();
    }

    fn tab(&self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy { return; }
        if back && (self.first.is_focused(window) || self.scope.is_focused(window)) {
            self.submit_focus.focus(window, cx);
        } else if !back && (self.submit_focus.is_focused(window) || self.scope.is_focused(window)) {
            self.first.focus(window, cx);
        } else if back {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.busy { return; }
        let k = &event.keystroke;
        if k.key == "escape" { self.close(window, cx); return; }
        if k.modifiers.control && k.key == "enter" { self.submit(window, cx); return; }
    }

    fn can_submit(&self, cx: &App) -> bool {
        !self.busy && self.client.is_some()
            && !self.name.read(cx).value().trim().is_empty()
            && !self.url.read(cx).value().trim().is_empty()
            && PathBuf::from(self.folder.read(cx).value().as_str()).is_absolute()
            && self.owner.upgrade().is_some_and(|v| v.read(cx).client.as_ref()
                .zip(self.client.as_ref()).is_some_and(|(a, b)| a.same_engine(b)))
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy { return; }
        self.dismiss(cx);
        let _ = self.owner.update(cx, |v, cx| {
            v.confirm = None;
            v.focus.focus(window, cx);
            cx.notify();
        });
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.client.is_none() { return; }
        let name = self.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.message = Some("Enter a file name.".into());
            cx.notify();
            return;
        }
        if name.contains(['/', '\\', '\0']) {
            self.message = Some("The file name cannot contain / or \\.".into());
            cx.notify();
            return;
        }
        let url = self.url.read(cx).value().trim().to_owned();
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("magnet:")) {
            self.message = Some("Enter an http, https or magnet link.".into());
            cx.notify();
            return;
        }
        let folder = self.folder.read(cx).value().trim().to_owned();
        if !PathBuf::from(&folder).is_absolute() {
            self.message = Some("Enter a full folder path.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.client.clone() else { return };
        let mut headers = Vec::new();
        if let Some(c) = self.prompt.cookie.as_deref().filter(|c| !c.is_empty()) {
            headers.push(json!(format!("Cookie: {c}")));
        }
        if let Some(ua) = self.prompt.user_agent.as_deref().filter(|u| !u.is_empty()) {
            headers.push(json!(format!("User-Agent: {ua}")));
        }
        let mut options = json!({
            "dir": folder,
            "out": name,
            "pause": self.start == Start::Paused,
            "hd-queue": self.start == Start::Queue,
            "hd-sort-by-kind": self.by_kind,
            "hd-from-sheet": true,
        });
        if !headers.is_empty() { options["header"] = json!(headers); }
        if let Some(r) = self.prompt.referer.as_deref().filter(|r| !r.is_empty()) {
            options["referer"] = json!(r);
        }
        if let Some(f) = self.prompt.final_url.as_deref().filter(|f| !f.is_empty() && *f != url) {
            options["hd-fallback-uri"] = json!(f);
        }
        let id = self.prompt.id;
        self.busy = true;
        self.message = None;
        self.scope.focus(window, cx);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move {
                let added = client.rpc("aria2.addUri", vec![json!([url]), options]);
                if added.is_ok() { let _ = client.rpc("hd.dismissPrompt", vec![json!(id)]); }
                added
            }).await;
            let _ = this.update_in(cx, |s, window, cx| {
                s.busy = false;
                match result {
                    Ok(_) => {
                        s.committed = true;
                        let _ = s.owner.update(cx, |v, cx| {
                            v.confirm = None;
                            v.focus.focus(window, cx);
                            cx.notify();
                        });
                    }
                    Err(error) => {
                        s.message = Some(error);
                        s.name.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                }
            });
        }).detach();
    }
}

impl Render for ConfirmPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.owner.upgrade() else { return div().into_any_element() };
        let v = owner.read(cx);
        let p = v.look.palette;
        let animate = v.look.animations && !cx.reduce_motion();
        let offline = v.offline.is_some();
        let loading = v.loading;
        let enabled = self.can_submit(cx);
        let size = window.viewport_size();
        let inset = px(12.) + window.client_inset().unwrap_or_default();
        let width = (size.width - inset * 2.).min(rems(35.).to_pixels(window.rem_size()));
        let height = size.height - inset * 2.;
        let compact = width < rems(26.).to_pixels(window.rem_size());
        let pad = if compact { space::SM } else { space::LG };
        let name_focused = self.name.focus_handle(cx).is_focused(window);
        let url_focused = self.url.focus_handle(cx).is_focused(window);
        let folder_focused = self.folder.focus_handle(cx).is_focused(window);
        let url_border = if url_focused { p.accent } else { p.border };
        let mut fields = v_flex().gap(space::SM);
        // "Links, one per line" becomes "URL"
        fields = fields.child(v_flex().flex_none().gap(space::XS)
            .child(ty::LABEL.apply(div()).child("URL"))
            .child(div().rounded(radius::SMALL).border(BORDER).border_color(url_border)
                .child(Textarea::dialog(&self.url, |_, _, _, _| {}, p.content, Some(url_border)))));
        let file_size = self.size();
        let short = self.free.is_some_and(|free| file_size > free);
        let free = match self.free {
            Some(n) if short => format!("Not enough space · {} free", bytes(n)),
            Some(n) => format!("{} free", bytes(n)),
            None if self.checking_disk => "Checking space…".into(),
            None => "Free space unavailable".into(),
        };
        let directory = self.folder.read(cx).value();
        let absolute = std::path::Path::new(directory.as_str()).is_absolute();
        fields = fields.child(v_flex().flex_none().gap(space::XS).border_t(BORDER).border_color(p.divider).pt(space::SM)
            .child(h_flex().flex_wrap().gap(space::XS).justify_between()
                .child(ty::LABEL.apply(div()).child("Save to"))
                .child(ty::CAPTION.apply(div()).text_color(if short { p.danger } else { p.secondary }).child(free)))
            .child(h_flex().gap(space::XS)
                .child(div().min_w_0().flex_1().child(Input::new(&self.folder, |_, _, _, _| {}).appearance(false)
                    .rounded(radius::SMALL).bg(p.content).h(rems(2.)).border(px(2.))
                    .border_color(if folder_focused { p.accent } else { p.border })))
                .child(button("folder", "Choose folder", p).size(rems(2.)).child(Icon::new(I::FolderOpen).size(icon::MD))
                    .on_click(cx.listener(|s, _, window, cx| s.browse(window, cx)))))
            .when(!absolute, |d| d.child(ty::CAPTION.apply(div()).text_color(p.danger).child("Enter a full folder path.")))
            .child(h_flex().child(button("kind", "Use subfolders by file type", p).h(rems(2.)).aria_selected(self.by_kind)
                .child(Icon::new(if self.by_kind { I::SquareCheck } else { I::Square }).size(icon::MD))
                .child("Group by file type")
                .on_click(cx.listener(|s, _, _, cx| { s.by_kind ^= true; cx.notify(); })))));
        let intro = rf_ui::motion::fade(0., 1., self.opened.elapsed(), motion::STANDARD, animate);
        if intro < 1. { window.request_animation_frame(); }
        // Start controls moved down to the bottom row, next to Cancel and Download.
        let mut start_row = h_flex().gap(space::XS);
        for start in [Start::Now, Start::Queue, Start::Paused] {
            let word = start.label();
            start_row = start_row.child(control(word, word, p, self.start == start).aria_selected(self.start == start)
                .on_click(cx.listener(move |s, _, _, cx| { s.start = start; cx.notify(); })));
        }
        let card = tokens::raised(v_flex()).w(width).max_h(height).py(pad).gap(space::SM).bg(p.card).border_color(p.border)
            .child(h_flex().px(pad).flex_none().gap(space::SM)
                // The title becomes the editable file name.
                .child(div().flex_1().min_w_0().child(Input::new(&self.name, |_, _, _, _| {}).appearance(false)
                    .rounded(radius::SMALL).bg(p.content).h(rems(2.)).border(px(2.))
                    .border_color(if name_focused { p.accent } else { p.border })))
                .child(button("close", "Close · Esc", p).track_focus(&self.first).size(rems(2.))
                    .child(Icon::new(I::X).size(icon::MD)).on_click(cx.listener(|s, _, window, cx| s.close(window, cx)))))
            .child(v_flex().relative().min_h_0()
                .child(fields.id("fields").min_h_0().px(pad).overflow_y_scroll().restrict_scroll_to_axis().track_scroll(&self.scroll))
                .child(Scrollbar::vertical("confirm-scroll", &self.scroll, ScrollbarMode::Hover)))
            .when(loading, |d| d.child(div().px(pad).text_color(p.secondary).child("Connecting to engine…")))
            .when(offline, |d| d.child(h_flex().px(pad).gap(space::SM)
                .child(div().flex_1().text_color(p.danger).child("Engine offline"))
                .child(control("connect", "Retry", p, false).on_click(cx.listener(|s, _, _, cx| {
                    let _ = s.owner.update(cx, |v, cx| v.connect(cx));
                })))))
            .children(self.message.clone().map(|msg| ty::CAPTION.apply(div()).px(pad).text_color(p.danger).child(msg)))
            .child(h_flex().flex_none().flex_wrap().items_center().gap(space::XS).px(pad).pt(space::XS)
                .child(start_row)
                .child(div().flex_1())
                .child(control("cancel", "Cancel", p, false).on_click(cx.listener(|s, _, window, cx| s.close(window, cx))))
                .child(button("submit", "Download · Ctrl+Enter", p).track_focus(&self.submit_focus).h(rems(2.)).px(space::SM)
                    .bg(p.accent).text_color(p.accent_text).focus_visible(|s| s.border_color(p.text))
                    .hover(|s| s.bg(p.accent.opacity(0.9))).active(|s| s.bg(p.accent.opacity(0.8)))
                    .when(!enabled, |d| d.opacity(0.5).cursor_default())
                    .child(if self.busy { "Adding…" } else { "Download" })
                    .on_click(cx.listener(|s, _, window, cx| s.submit(window, cx)))));
        v_flex().id("confirm-dialog").absolute().inset_0().occlude().items_center().justify_center()
            .role(Role::AlertDialog).aria_label("Add download").bg(dialog::VEIL).opacity(intro)
            .track_focus(&self.scope).tab_group().key_context("RfDialog")
            .on_action(cx.listener(|s, _: &NextField, window, cx| s.tab(false, window, cx)))
            .on_action(cx.listener(|s, _: &PreviousField, window, cx| s.tab(true, window, cx)))
            .on_key_down(cx.listener(Self::key))
            .on_any_mouse_down(|_, window, cx| { window.prevent_default(); cx.stop_propagation(); })
            .child(card)
            .when(self.busy, |d| d.child(div().absolute().inset_0().occlude()))
            .into_any_element()
    }
}

impl Downloads {
    pub fn open_prompt(&mut self, prompt: DownloadPrompt, window: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Downloads;
        self.more = None;
        self.banner = None;
        self.sort_open = false;
        let owner = cx.weak_entity();
        let folder = self.state.options["dir"].as_str().map(str::to_owned)
            .unwrap_or_else(|| self.places.downloads.to_string_lossy().into_owned());
        let limited = self.state.concurrent > 0;
        let by_kind = self.state.options["hd-sort-by-kind"] == "true";
        let client = self.client.clone();
        self.confirm = Some(cx.new(|cx| {
            let mut dialog = ConfirmPrompt::new(owner, prompt, folder, limited, by_kind, window, cx);
            dialog.client = client;
            dialog
        }));
        cx.notify();
    }
}
