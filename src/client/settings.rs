//! Local window chrome lives outside the video input controller.
use super::{
    Client, CursorMode, Shared,
    displays::{Mirror, Selection},
    local_mode,
};
use crate::{config, inputmap::Hotkey, proto};
use gtk4::{gdk, gio, glib, prelude::*};

pub(super) fn controls(this: &Shared, bar: &gtk4::HeaderBar, overlay: &gtk4::Overlay) {
    let button = || {
        let b = gtk4::Button::from_icon_name("emblem-system-symbolic");
        b.add_css_class("tonari-control");
        b.update_property(&[gtk4::accessible::Property::Label("設定")]);
        b.set_tooltip_text(Some("画面・入力・再接続・終了  (Ctrl+Alt+Shift+,)"));
        let weak = this.borrow().weak.clone();
        b.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                show(&c);
            }
        });
        b
    };
    bar.pack_start(&button());
    let full = gtk4::Button::from_icon_name("view-fullscreen-symbolic");
    full.add_css_class("tonari-control");
    full.update_property(&[gtk4::accessible::Property::Label("全画面")]);
    full.set_tooltip_text(Some("全画面  (Ctrl+Alt+Shift+X)"));
    let weak = this.borrow().weak.clone();
    full.connect_clicked(move |_| {
        if let Some(c) = weak.upgrade() {
            Client::hotkey(&c, Hotkey::Fullscreen);
        }
    });
    bar.pack_start(&full);

    // In fullscreen the window manager hides the entire title bar.
    let floating = button();
    floating.set_halign(gtk4::Align::Center);
    floating.set_valign(gtk4::Align::Start);
    floating.set_visible(false);
    overlay.add_overlay(&floating);
    let motion = gtk4::EventControllerMotion::new();
    motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let surface = this.borrow().window.downgrade();
    let b = floating.clone();
    motion.connect_motion(move |_, x, y| {
        if let Some(w) = surface.upgrade() {
            let near = (x - f64::from(w.width()) / 2.).abs() < 40.;
            b.set_visible(
                w.is_fullscreen()
                    && near
                    && (y <= 4. || b.is_visible() && y < f64::from(b.height() + 8)),
            );
        }
    });
    overlay.add_controller(motion);
    this.borrow()
        .window
        .connect_fullscreened_notify(move |_| floating.set_visible(false));
}

fn save(opts: &super::ConnectOptions) -> anyhow::Result<()> {
    let size = opts
        .size
        .map_or_else(|| "auto".into(), |(w, h)| format!("{w}x{h}"));
    let refresh = opts
        .refresh
        .map_or_else(|| "auto".into(), |hz| hz.to_string());
    let text = format!(
        "[client]\nsize = {size}\nrefresh = {refresh}\nmonitor = {}\nmirror_monitors = {}\nrelative_to = {}\nposition = {}\nmirror = {}\nedge_switch = {}\nedge_position = {}\nprotect_corners = {}\nview_only = {}\nwindowed = {}\ngrab_shortcuts = {}\ncursor = {}\nlocal_cursor = {}\nclipboard = {}\nreconnect = {}\nstats = {}\nrepair = {}\nadaptive_bitrate = {}\nmax_bitrate = {}\n",
        opts.monitor,
        opts.selection.config(),
        opts.relative_to.as_deref().unwrap_or("primary"),
        opts.position.map_or("auto", |s| s.name()),
        opts.mirror,
        opts.edge,
        opts.side.map_or("auto", |s| s.name()),
        opts.protect_corners,
        opts.view_only,
        opts.windowed,
        opts.grab_shortcuts,
        opts.cursor.name(),
        opts.cursor != CursorMode::Remote,
        opts.clipboard,
        opts.reconnect,
        opts.stats,
        opts.repair,
        opts.adaptive,
        opts.max_kbps
    );
    std::fs::create_dir_all(config::state_dir())?;
    gio::File::for_path(config::view_path(&opts.host, opts.port)).replace_contents(
        text.as_bytes(),
        None,
        false,
        gio::FileCreateFlags::PRIVATE | gio::FileCreateFlags::REPLACE_DESTINATION,
        gio::Cancellable::NONE,
    )?;
    Ok(())
}

pub(super) fn show(this: &Shared) {
    this.borrow_mut().leave_video();
    let owner = Client::owner(this);
    let this = &owner;
    let c = this.borrow();
    let parent = c.window.clone();
    let opts = c.opts.clone();
    let dialog = gtk4::Window::builder()
        .title("tonari の設定")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(440)
        .default_height(680)
        .build();
    let header = gtk4::HeaderBar::new();
    let apply = gtk4::Button::with_label("保存して適用");
    apply.add_css_class("suggested-action");
    header.pack_end(&apply);
    dialog.set_titlebar(Some(&header));
    let list = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    list.set_margin_start(20);
    list.set_margin_end(20);
    list.set_margin_top(12);
    list.set_margin_bottom(20);
    let scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&list)
        .build();
    dialog.set_child(Some(&scroll));
    let label = |text: &str, class: &str| {
        let l = gtk4::Label::builder()
            .label(text)
            .wrap(true)
            .xalign(0.)
            .build();
        if !class.is_empty() {
            l.add_css_class(class);
        }
        list.append(&l);
        l
    };
    let heading = |text: &str| label(text, "heading").set_margin_top(8);
    let check = |text: &str, active| {
        let button = gtk4::CheckButton::with_label(text);
        button.set_active(active);
        list.append(&button);
        button
    };
    let connected = c.receiver.is_some();
    let state = if connected {
        format!("接続中  {} × {}", c.stream.0, c.stream.1)
    } else if c.link.is_some() || c.retry.is_some() {
        "接続待ち".into()
    } else {
        "切断中".into()
    };
    heading(&format!("{}    {state}", opts.host));
    let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    list.append(&actions);
    for (title, act) in [
        ("再接続", Client::restart as fn(&Shared)),
        ("切断", Client::disconnect),
        ("終了", |c: &Shared| Client::hotkey(c, Hotkey::Quit)),
    ] {
        let b = gtk4::Button::with_label(title);
        let weak = c.weak.clone();
        let d = dialog.downgrade();
        b.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.close();
            }
            if let Some(c) = weak.upgrade() {
                act(&c);
            }
        });
        actions.append(&b);
    }
    let reconnect = check("接続が切れたら自動で再接続", opts.reconnect);
    heading("画面");
    let mirror = check("ミラーのみ（拡張画面を追加しない）", opts.mirror);
    let monitors = WidgetExt::display(&parent).monitors();
    let names = gtk4::StringList::new(&[]);
    let destinations = gtk4::StringList::new(&["指定なし"]);
    for monitor in monitors.iter::<gdk::Monitor>().flatten() {
        let name = monitor
            .connector()
            .or_else(|| monitor.model())
            .unwrap_or_default();
        let title = format!(
            "{}  {} × {}",
            name,
            monitor.geometry().width(),
            monitor.geometry().height()
        );
        names.append(&title);
        destinations.append(&title);
    }
    let snapshot = c.screens.clone();
    let mut selected = Vec::new();
    let mut anchors = vec!["メイン画面".to_string()];
    let mut ids = Vec::new();
    if !snapshot.is_empty() || !opts.selection.0.is_empty() {
        label("ミラーする画面と手元の表示先", "");
        label(
            "複数選べます。表示先の指定がない場合、最初の映像は手元の既定の画面、残りは別ウィンドウに表示します。拡張を使う場合は拡張画面が最初です。",
            "tonari-hint",
        );
        for (i, screen) in snapshot.iter().enumerate() {
            let title = format!(
                "{}  {}  {} × {}{}",
                i + 1,
                screen.connector,
                screen.width,
                screen.height,
                if screen.primary {
                    "（メイン）"
                } else {
                    ""
                }
            );
            anchors.push(title.clone());
            ids.push(screen.connector.clone());
            let initial = opts
                .selection
                .0
                .iter()
                .find(|v| v.source == screen.connector);
            let on = check(&title, initial.is_some());
            let destination =
                gtk4::DropDown::new(Some(destinations.clone()), None::<gtk4::Expression>);
            destination.set_selected(
                initial
                    .and_then(|v| v.local)
                    .filter(|&m| m < monitors.n_items())
                    .map_or(0, |m| m + 1),
            );
            destination.update_property(&[gtk4::accessible::Property::Label(&format!(
                "{title} の表示先"
            ))]);
            on.bind_property("active", &destination, "visible")
                .sync_create()
                .build();
            list.append(&destination);
            selected.push((screen.connector.clone(), on, destination));
        }
        for view in &opts.selection.0 {
            if !ids.contains(&view.source) {
                let on = check(&format!("{}（未接続）", view.source), true);
                let destination =
                    gtk4::DropDown::new(Some(destinations.clone()), None::<gtk4::Expression>);
                destination.set_selected(view.local.map_or(0, |m| m.saturating_add(1)));
                selected.push((view.source.clone(), on, destination));
            }
        }
    }
    label(
        "ミラーのみで選択がない場合はメイン画面を共有します。他の画面には接続先の allow_displays が必要です。",
        "tonari-hint",
    );
    if let Some(anchor) = &opts.relative_to
        && !ids.contains(anchor)
    {
        ids.push(anchor.clone());
        anchors.push(format!("{anchor}（未接続）"));
    }
    let anchor =
        gtk4::DropDown::from_strings(&anchors.iter().map(String::as_str).collect::<Vec<_>>());
    anchor.set_selected(
        ids.iter()
            .position(|s| Some(s) == opts.relative_to.as_ref())
            .map_or(0, |i| i as u32 + 1),
    );
    mirror
        .bind_property("active", &anchor, "sensitive")
        .invert_boolean()
        .sync_create()
        .build();
    label("拡張の基準にする接続先の画面", "").set_mnemonic_widget(Some(&anchor));
    list.append(&anchor);
    let sides = [
        None,
        Some(proto::Side::Left),
        Some(proto::Side::Right),
        Some(proto::Side::Top),
        Some(proto::Side::Bottom),
    ];
    let position = gtk4::DropDown::from_strings(&[
        "接続先の設定に従う",
        "基準画面の左",
        "基準画面の右",
        "基準画面の上",
        "基準画面の下",
    ]);
    position.set_selected(sides.iter().position(|s| *s == opts.position).unwrap() as u32);
    mirror
        .bind_property("active", &position, "sensitive")
        .invert_boolean()
        .sync_create()
        .build();
    label("追加画面の位置", "").set_mnemonic_widget(Some(&position));
    list.append(&position);
    label(
        "配置の指定には接続先の allow_position が必要です。他の画面と重なる場合は元の配置を保ちます。",
        "tonari-hint",
    );
    let display = gtk4::DropDown::new(Some(names), None::<gtk4::Expression>);
    display.set_selected(opts.monitor.min(monitors.n_items().saturating_sub(1)));
    label("手元の既定の画面（全画面表示と自動設定）", "").set_mnemonic_widget(Some(&display));
    list.append(&display);
    label("解像度", "");
    let sizes = [
        "自動（手元の画面）",
        "1280x720",
        "1600x900",
        "1920x1080",
        "1920x1200",
        "2560x1440",
        "3840x2160",
        "サイズを指定",
    ];
    let size = gtk4::DropDown::from_strings(&sizes);
    let custom = gtk4::Entry::builder()
        .placeholder_text("幅x高さ  例 1366x768")
        .build();
    let other = (sizes.len() - 1) as u32;
    if let Some((w, h)) = opts.size {
        let value = format!("{w}x{h}");
        custom.set_text(&value);
        size.set_selected(
            sizes
                .iter()
                .position(|&s| s == value)
                .map_or(other, |i| i as u32),
        );
    }
    custom.set_visible(size.selected() == other);
    let field = custom.clone();
    size.connect_selected_notify(move |s| field.set_visible(s.selected() == other));
    list.append(&size);
    list.append(&custom);
    label("拡張画面のリフレッシュレート（Hz）", "");
    let refresh = gtk4::Entry::builder()
        .placeholder_text("自動（手元の画面に合わせる）")
        .input_purpose(gtk4::InputPurpose::Number)
        .build();
    if let Some(hz) = opts.refresh {
        refresh.set_text(&hz.to_string());
    }
    mirror
        .bind_property("active", &refresh, "sensitive")
        .invert_boolean()
        .sync_create()
        .build();
    list.append(&refresh);
    label(
        "拡張は 1〜360 Hz、空欄で自動です。重いときは 60 Hz を試してください。ミラーでは解像度が映像の上限になり、Hz は接続先の値を使います。画面の変更時は再接続します。",
        "tonari-hint",
    );
    let full = check("全画面で表示", parent.is_fullscreen());
    let stats = check("フレームレートと通信状況を表示", c.stats.is_visible());
    heading("映像と通信");
    let mut caps = vec![0, 3000, 5000, 8000, 10000, 15000, 20000, 30000];
    if !caps.contains(&opts.max_kbps) {
        caps.push(opts.max_kbps);
        caps.sort_unstable();
    }
    let mut names: Vec<_> = caps
        .iter()
        .map(|&cap| {
            if cap == 0 {
                String::from("接続先の上限を使う")
            } else {
                format!("上限 {} Mbit/s", f64::from(cap) / 1000.)
            }
        })
        .collect();
    names.push("上限を指定（kbit/s）".into());
    let cap = gtk4::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    cap.set_selected(caps.iter().position(|v| *v == opts.max_kbps).unwrap_or(0) as u32);
    list.append(&cap);
    let custom_cap = gtk4::Entry::builder()
        .visible(false)
        .input_purpose(gtk4::InputPurpose::Digits)
        .placeholder_text("500〜500000 kbit/s")
        .build();
    let field = custom_cap.clone();
    let other_cap = caps.len() as u32;
    cap.connect_selected_notify(move |s| field.set_visible(s.selected() == other_cap));
    list.append(&custom_cap);
    let adaptive = check("混雑時にビットレートを自動調整", opts.adaptive);
    let repair = check("欠けた映像パケットを再送", opts.repair);
    if connected && !c.supports_repair {
        label(
            "保存した通信設定を使うには、接続先を 0.4.1 以降に更新してください。",
            "tonari-hint",
        );
    } else if connected && c.host_max_kbps == 0 {
        label(
            "接続先のビットレートは固定です。再送の設定だけが反映されます。",
            "tonari-hint",
        );
    } else if connected {
        label(
            &format!(
                "接続先の上限は {} Mbit/s です。保存すると接続を維持したまま反映します。",
                f64::from(c.host_max_kbps) / 1000.
            ),
            "tonari-hint",
        );
    } else {
        label("接続先の上限を超える値は使用しません。", "tonari-hint");
    }
    heading("入力と共有");
    let view = check("閲覧専用（Ctrl+Alt+Shift+Z）", opts.view_only);
    label(
        "閲覧中はキー、マウス、画面端の移動、クリップボード共有を停止します。",
        "tonari-hint",
    );
    let edge = check("画面端から接続先の本体へ移動", opts.edge);
    let side = gtk4::DropDown::from_strings(&[
        "自動（接続先のディスプレイ設定）",
        "この PC の左",
        "この PC の右",
        "この PC の上",
        "この PC の下",
    ]);
    side.set_selected(sides.iter().position(|s| *s == opts.side).unwrap_or(0) as u32);
    label("手元から接続先の本体へ移る方向", "").set_mnemonic_widget(Some(&side));
    list.append(&side);
    let corners = check("画面の隅では切り替えない", opts.protect_corners);
    let status = if c.edge_ready {
        "有効です。手元に続く端か Ctrl+Alt+Shift+D で戻ります。"
    } else if connected && opts.edge && c.layout.is_none() {
        "接続先の更新と allow_mirror の許可が必要です。"
    } else if opts.edge
        && opts.side.is_none()
        && c.layout
            .as_ref()
            .is_some_and(|t| t.routes(None, None).is_empty())
    {
        "配置を判定できません。接続先の位置を選んでください。"
    } else {
        "ミラー時は位置を指定してください。切り替えには GNOME の入力共有許可が必要です。"
    };
    label(status, "tonari-hint");
    label("カーソルの表示", "");
    let cursors = [CursorMode::Remote, CursorMode::Local, CursorMode::Both];
    let cursor =
        gtk4::DropDown::from_strings(&["接続先（形状も反映）", "手元だけ（遅延を抑える）", "両方"]);
    cursor.set_selected(cursors.iter().position(|m| *m == opts.cursor).unwrap() as u32);
    list.append(&cursor);
    label(
        "接続先のマウスも使う場合は「接続先」か「両方」を選びます。「手元だけ」への切り替えと解除は再接続します。",
        "tonari-hint",
    );
    let grab = check(
        "映像をクリックしてショートカットを転送",
        opts.grab_shortcuts,
    );
    label(
        "映像の外では手元に戻ります。Alt+Tab や Super の転送には GNOME の許可が必要です。",
        "tonari-hint",
    );
    let clipboard = check("クリップボードとファイルを共有", opts.clipboard);
    label(
        if connected && !c.clipboard {
            "接続先で共有が無効です。接続先の tonari を更新し、[server] の clipboard を true にしてください。"
        } else if connected && c.files.enabled {
            "オンの間は、手元と接続先のどちらでコピーしても、もう一方で貼り付けられます。ファイルは貼った時に送ります。接続先でコピーした物はタイトルバーの名前を手元のフォルダーへドラッグでき、映像にドロップしたファイルは接続先のダウンロード/tonari に保存します。"
        } else {
            "オンの間は、手元と接続先のどちらでコピーしても、もう一方で貼り付けられます（テキストと画像）。ファイルも渡すには、接続先の ~/.config/tonari/config の [server] に clipboard = true と files = true を入れて、systemctl --user restart tonari.service を実行します。"
        },
        "tonari-hint",
    );
    for control in [&edge, &grab, &clipboard] {
        view.bind_property("active", control, "sensitive")
            .invert_boolean()
            .sync_create()
            .build();
    }
    let direction = side.clone();
    let protect = corners.clone();
    let update = move |edge: &gtk4::CheckButton| {
        let enabled = edge.is_sensitive() && edge.is_active();
        direction.set_sensitive(enabled);
        protect.set_sensitive(enabled);
    };
    update(&edge);
    edge.connect_toggled(update.clone());
    edge.connect_sensitive_notify(update);
    let weak = c.weak.clone();
    drop(c);

    let d = dialog.downgrade();
    let error_bar = gtk4::Label::builder().wrap(true).visible(false).build();
    error_bar.add_css_class("error");
    list.prepend(&error_bar);
    apply.connect_clicked(move |_| {
        let Some(this) = weak.upgrade() else {
            return;
        };
        let fail = |msg: &str| {
            error_bar.set_text(msg);
            error_bar.set_visible(true);
            scroll.vadjustment().set_value(0.);
        };
        let mut next = opts.clone();
        let idx = size.selected();
        next.size = if idx == 0 {
            None
        } else {
            let val = if idx == other {
                custom.text().to_string()
            } else {
                sizes[idx as usize].to_string()
            };
            match proto::parse_size(val.trim()) {
                Ok((w, h)) if w % 2 == 0 && h % 2 == 0 => Some((w, h)),
                _ => return fail("幅と高さは 64〜8192 の偶数で指定してください。"),
            }
        };
        if this.borrow().screens != snapshot {
            return fail("画面構成が変わりました。設定を開き直してください。");
        }
        next.relative_to = anchor
            .selected()
            .checked_sub(1)
            .and_then(|i| ids.get(i as usize).cloned());
        let mut views: Vec<_> = selected
            .iter()
            .filter(|(_, on, _)| on.is_active())
            .map(|(source, _, dest)| Mirror {
                source: source.clone(),
                local: dest.selected().checked_sub(1),
            })
            .collect();
        // Saving an unrelated setting must not reorder existing windows.
        views.sort_by_key(|v| {
            opts.selection
                .0
                .iter()
                .position(|old| old.source == v.source)
                .unwrap_or(usize::MAX)
        });
        next.selection = Selection(views);
        if next.selection.check().is_err() {
            return fail(
                "同じ手元の画面を複数回指定しています。別の画面か「指定なし」を選んでください。",
            );
        }
        next.position = sides[position.selected() as usize];
        next.monitor = display.selected();
        if next.monitor >= monitors.n_items() {
            return fail("手元の画面を選び直してください。");
        }
        next.refresh = if refresh.text().trim().is_empty() {
            None
        } else if let Ok(hz) = proto::parse_refresh(&refresh.text()) {
            Some(hz)
        } else {
            return fail("リフレッシュレートは 1〜360 Hz で指定してください。");
        };
        next.max_kbps = match caps.get(cap.selected() as usize) {
            Some(&kbps) => kbps,
            None => match crate::parse_max_bitrate(&custom_cap.text()) {
                Ok(kbps @ 500..) => kbps,
                _ => return fail("上限は 500〜500000 kbit/s で指定してください。"),
            },
        };
        next.adaptive = adaptive.is_active();
        next.repair = repair.is_active();
        next.mirror = mirror.is_active();
        next.edge = edge.is_active();
        next.protect_corners = corners.is_active();
        next.view_only = view.is_active();
        next.side = sides[side.selected() as usize];
        next.windowed = !full.is_active();
        next.stats = stats.is_active();
        next.reconnect = reconnect.is_active();
        next.grab_shortcuts = grab.is_active();
        next.cursor = cursors[cursor.selected() as usize];
        next.clipboard = clipboard.is_active();
        if (next.mirror || !next.selection.0.is_empty())
            && this
                .borrow()
                .link
                .as_ref()
                .is_some_and(|l| l.is_ready() && !l.allows_mirror())
        {
            return fail("接続先でミラー共有が許可されていません。");
        }
        if save(&next).is_err() {
            return fail("設定を保存できません。保存先の権限を確認してください。");
        }
        if let Some(d) = d.upgrade() {
            d.close();
        }
        apply_options(&this, next);
    });
    let esc = gtk4::EventControllerKey::new();
    let d = dialog.downgrade();
    esc.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape
            && let Some(d) = d.upgrade()
        {
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(esc);
    dialog.present();
}

pub(super) fn apply_options(this: &Shared, next: super::ConnectOptions) {
    let (w, h, hz, monitor) = local_mode(&next);
    let previous = this.borrow().request;
    let opts = this.borrow().opts.clone();
    let parent = this.borrow().window.clone();
    let full = !next.windowed;
    // Compare modes only if their settings changed. Docking or a new local
    // resolution must not recreate the remote monitor on an unrelated change.
    let mode_changed = (next.size, next.refresh, next.local_index())
        != (opts.size, opts.refresh, opts.local_index());
    let restart = (mode_changed && (w, h) != (previous.0, previous.1))
        || next.mirror != opts.mirror
        || next.source() != opts.source()
        || (next.cursor == CursorMode::Local) != (opts.cursor == CursorMode::Local)
        || (!next.mirror
            && (next.edge != opts.edge
                || next.position != opts.position
                || (mode_changed && hz != previous.2)));
    let move_fullscreen = full && next.local_index() != opts.local_index();
    {
        let mut c = this.borrow_mut();
        if mode_changed || restart {
            c.request = (w, h, hz);
        }
        c.stats.set_visible(next.stats);
        c.set_cursor_hidden(false);
        if next.mirror != opts.mirror || next.selection != opts.selection {
            c.other_selection = None;
        }
        c.opts = next;
        c.view_indicator.set_visible(c.opts.view_only);
        if !c.opts.reconnect
            && let Some(retry) = c.retry.take()
        {
            retry.remove();
            c.set_status(Some("自動再接続を停止しました。設定から再接続できます"));
        }
    }
    if move_fullscreen && let Some(m) = monitor {
        parent.fullscreen_on_monitor(&m);
    } else if full != parent.is_fullscreen() {
        Client::hotkey(this, Hotkey::Fullscreen);
    }
    if restart {
        Client::restart(this);
    } else {
        let mut c = this.borrow_mut();
        c.sync_video();
        c.sync_edge();
        c.focus_changed();
        drop(c);
        Client::sync_extras(this);
    }
}
