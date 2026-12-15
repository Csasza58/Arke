//! Settings > About > Updates: channel, auto-check, current state and the next action.
//! Also the "update available" badge on the sidebar Settings entry. Logic lives in `update.rs`.

use std::borrow::Cow;

use gpui::{
    AnimationExt as _, AnyElement, App, ClickEvent, Context, SharedString, Window, div, prelude::*,
    svg,
};
use rust_i18n::t;

use super::Workspace;
use super::settings_panel::{SettingsEvent, SettingsPanel, Ui, choice_with, expander_spoken, set};
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::build_info::{self, Channel};
use crate::keynav::KeyStop as _;
use crate::settings::Settings;
use crate::theme;
use crate::update::{self, UpdateState};

/// Summary text on the right side of the card: the update status. The version itself is shown
/// once, in the About header.
fn summary(state: &UpdateState) -> String {
    match state {
        UpdateState::Idle => t!("update.never_checked").into_owned(),
        UpdateState::Checking => t!("update.checking").into_owned(),
        UpdateState::UpToDate => t!("update.up_to_date").into_owned(),
        UpdateState::Available(r) => t!("update.available", version = r.version).into_owned(),
        UpdateState::Downloading(..) => t!("update.downloading_short").into_owned(),
        UpdateState::Ready(..) => t!("update.ready_short").into_owned(),
        UpdateState::Canceled(..) => t!("update.canceled_short").into_owned(),
        UpdateState::Failed(_) => t!("update.failed_short").into_owned(),
    }
}

pub(super) fn update_card(
    s: &Settings,
    open: bool,
    shell: &dyn crate::shell::Shell,
    ui: &Ui,
    cx: &mut Context<SettingsPanel>,
) -> AnyElement {
    let state = UpdateState::get(cx);
    let spoken = summary(&state);
    let summary = div()
        .text_size(theme::fs_12())
        .text_color(if UpdateState::has_news(cx) {
            theme::signal()
        } else {
            theme::text_muted()
        })
        .child(summary(&state))
        .into_any_element();
    expander_spoken(
        "update",
        Icon::Update,
        t!("update.title"),
        (t!("update.desc_short"), Some(spoken)),
        summary,
        open,
        body(
            s,
            &state,
            crate::update_quiet::hidden(cx),
            crate::update_quiet::host(cx).has_source(),
            shell,
            ui,
            cx.weak_entity(),
        ),
        cx,
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "One arm per update state, kept in order so they are easy to compare"
)]
fn body(
    s: &Settings,
    state: &UpdateState,
    quiet: bool,
    source: bool,
    shell: &dyn crate::shell::Shell,
    ui: &Ui,
    panel: gpui::WeakEntity<SettingsPanel>,
) -> AnyElement {
    // Scoop or winget owns the exe: channels and checks don't apply, point at its command instead.
    if let Some(manager) = update::package_manager() {
        // Installed from a release's package with no repository to update it from: say how to
        // add one, or the command above finds nothing new.
        let repository = update::repository_missing().then(|| {
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(theme::s_8())
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(t!("update.repository", manager = manager.name()).into_owned()),
                )
                .child(button(
                    "update-repository",
                    t!("update.repository_how"),
                    false,
                    |_, _, cx| open_url(update::REPOSITORY_URL, cx),
                ))
        });
        return div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(status_line(
                Icon::Info,
                theme::text_muted(),
                t!(
                    "update.managed",
                    manager = manager.name(),
                    command = manager.update_command()
                )
                .into_owned(),
                None,
            ))
            .children(repository)
            .into_any_element();
    }
    // No releases repository (this fork): no channel, no automatic-update switch, no check.
    if !source {
        return div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(status_line(
                Icon::Info,
                theme::text_muted(),
                t!("update.no_source").into_owned(),
                None,
            ))
            .into_any_element();
    }
    let current = s.update_channel();
    let channel = choice_with(
        "update-channel",
        &[
            (Channel::Stable, Channel::Stable.label()),
            (Channel::Rc, Channel::Rc.label()),
            (Channel::Nightly, Channel::Nightly.label()),
        ],
        current,
        move |value, cx| {
            set(cx, move |st| st.update_channel_choice = Some(value));
            if value != current {
                update::channel_changed(value, cx);
            }
        },
        None,
        ui,
    );
    // Turning it on looks for an update right away, not at the next hourly round.
    let auto = crate::components::Switch::new("update-auto", s.update_auto)
        .key_stop()
        .on_toggle(|_, _, cx| {
            set(cx, |st| st.update_auto = !st.update_auto);
            update::auto_changed(cx);
        })
        .into_any_element();
    let mut out = div()
        .flex()
        .flex_col()
        .gap(theme::s_12())
        .child(row(
            t!("update.channel"),
            Some(t!("update.channel_desc")),
            channel,
        ))
        .child(row(t!("update.auto"), Some(t!("update.auto_desc")), auto));
    let channel = s.update_channel();
    let line = match state.clone() {
        UpdateState::Idle | UpdateState::UpToDate | UpdateState::Failed(_) => {
            let (icon, color, text) = match state {
                // A test version ahead of the stable release has nothing to update to, and no
                // downgrade is offered: say when it moves over by itself.
                UpdateState::UpToDate => update::ahead_of_stable(channel, build_info::VERSION)
                    .map_or_else(
                        || {
                            (
                                Icon::Check,
                                theme::signal(),
                                t!("update.up_to_date").into_owned(),
                            )
                        },
                        |version| {
                            (
                                Icon::Info,
                                theme::text_muted(),
                                t!("update.ahead_of_stable", version = version).into_owned(),
                            )
                        },
                    ),
                UpdateState::Failed(e) => (
                    Icon::Close,
                    theme::danger(),
                    t!("update.failed", error = e).into_owned(),
                ),
                _ => (
                    Icon::Info,
                    theme::text_muted(),
                    t!("update.never_checked").into_owned(),
                ),
            };
            status_line(
                icon,
                color,
                text,
                Some(button(
                    "update-check",
                    t!("update.check"),
                    true,
                    move |_, _, cx| {
                        update::start_check(channel, cx);
                    },
                )),
            )
        }
        UpdateState::Checking => status_line(
            Icon::Refresh,
            theme::text_muted(),
            t!("update.checking").into_owned(),
            None,
        ),
        UpdateState::Available(release) => {
            let notes = release.clone();
            let actions = div()
                .flex()
                .gap(theme::s_8())
                .child(button(
                    "update-notes",
                    t!("update.notes"),
                    false,
                    move |_, _, cx| {
                        let notes = notes.clone();
                        let _ = panel.update(cx, |_, cx| {
                            cx.emit(SettingsEvent::WhatsNew(
                                super::whats_new_page::Mode::Available(notes),
                            ));
                        });
                    },
                ))
                .child(button(
                    "update-install",
                    t!("update.install"),
                    true,
                    move |_, _, cx| {
                        update::start_download(release.clone(), cx);
                    },
                ))
                .into_any_element();
            status_line(
                Icon::Bolt,
                theme::signal(),
                t!("update.available", version = release_version(state)).into_owned(),
                Some(actions),
            )
        }
        // With automatic updates on a found version goes straight to downloading: the same line
        // that said "Checking", then the ready line (never "available" with buttons first).
        UpdateState::Downloading(release, got, total) => status_line(
            Icon::Refresh,
            theme::text_muted(),
            if quiet {
                found_downloading_text(&release.version, got, total)
            } else {
                downloading_text(&release.version, got, total)
            },
            None,
        ),
        UpdateState::Ready(release, exe) => status_line(
            Icon::Check,
            theme::signal(),
            t!("update.ready", version = release.version).into_owned(),
            Some(button(
                "update-restart",
                t!("update.restart"),
                true,
                move |_, _, cx| {
                    update::restart(&exe, cx);
                },
            )),
        ),
        UpdateState::Canceled(release, exe) => status_line(
            Icon::Close,
            theme::danger(),
            t!("update.canceled", version = release.version).into_owned(),
            Some(button(
                "update-retry",
                t!("update.retry"),
                true,
                move |_, _, cx| {
                    update::restart(&exe, cx);
                },
            )),
        ),
    };
    out = out
        .child(line)
        .children(
            s.update_checked
                .map(|checked| last_checked_line(checked, shell)),
        )
        .children(route_used());
    out.into_any_element()
}

/// The download route field (`update_route.rs`), with why it can't be used when it can't.
pub(super) fn route_row(
    text: &str,
    (input, focused): (&gpui::Entity<crate::text_input::TextInput>, bool),
) -> AnyElement {
    // Grows with the row, so the placeholder shows whole; never narrower than an address.
    let field = crate::components::field_frame(focused)
        .w_full()
        .child(input.clone());
    let (desc, color) = match crate::update_route::Route::parse(text) {
        Ok(_) => (t!("update.route_desc").into_owned(), theme::text_subtle()),
        Err(err) => (err.to_string(), theme::danger()),
    };
    let a11y = crate::a11y::active();
    let spoken = SharedString::from(desc.clone());
    div()
        .flex()
        .items_center()
        .gap(theme::s_12())
        .when(a11y, |d| {
            d.child(crate::a11y::described_scope(
                t!("update.route").into_owned().into(),
                Some(spoken),
            ))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .child(div().text_size(theme::fs_14()).child(t!("update.route")))
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(color)
                        .child(desc),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(theme::scaled_px(240.))
                .max_w(theme::scaled_px(420.))
                .child(field),
        )
        .when(a11y, |d| d.child(crate::a11y::end_label_scope()))
        .into_any_element()
}

/// Which way the last update request went, while a route is set: through it, or to GitHub
/// directly because it failed. Never a silent switch.
fn route_used() -> Option<AnyElement> {
    let (text, color) = match crate::update_route::last()? {
        crate::update_route::Used::Route(host) => (
            t!("update.route_used", host = host).into_owned(),
            theme::text_subtle(),
        ),
        // The update itself went fine: a note to look at the route, not an error.
        crate::update_route::Used::FellBack(host, error) => (
            t!("update.route_fell_back", host = host, error = error).into_owned(),
            theme::text_muted(),
        ),
    };
    Some(
        div()
            .px(theme::s_12())
            .text_size(theme::fs_12())
            .text_color(color)
            .child(text)
            .into_any_element(),
    )
}

/// "Downloading 0.4.0: 12.3 / 35.2 MB".
pub(super) fn downloading_text(version: &str, got: u64, total: u64) -> String {
    let mb = |b: u64| b as f64 / 1_048_576.0;
    t!(
        "update.downloading",
        version = version,
        got = format!("{:.1}", mb(got)),
        total = format!("{:.1}", mb(total))
    )
    .into_owned()
}

/// "Found 0.11.2, downloading in the background 43%" (no percent while the size is unknown).
pub(super) fn found_downloading_text(version: &str, got: u64, total: u64) -> String {
    if total == 0 {
        return t!("update.found_downloading_start", version = version).into_owned();
    }
    let percent = (got.saturating_mul(100) / total).min(100);
    t!(
        "update.found_downloading",
        version = version,
        percent = percent
    )
    .into_owned()
}

/// "Last checked: 5 minutes ago" under the status; a week or more ago, the date.
fn last_checked_line(checked: u64, shell: &dyn crate::shell::Shell) -> AnyElement {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    div()
        .id("update-last-checked")
        .debug_selector(|| "update-last-checked".to_owned())
        .px(theme::s_12())
        .text_size(theme::fs_12())
        .text_color(theme::text_subtle())
        .child(last_checked_text(checked, now, |at| {
            shell.format_time_short(at)
        }))
        .into_any_element()
}

/// `checked` and `now` are Unix seconds. Reuses the Home page's relative times; a date is
/// written by `date`, which is the shell's short date, the one the file list's Modified column
/// uses (the UI language's own form).
pub(super) fn last_checked_text(
    checked: u64,
    now: u64,
    date: impl FnOnce(std::time::SystemTime) -> String,
) -> String {
    use crate::home::Ago;
    use std::time::{Duration, UNIX_EPOCH};
    let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
    let when = match crate::home::ago(at(now), at(checked)) {
        Ago::JustNow => t!("home.just_now").into_owned(),
        Ago::Minutes(n) => tn!("home.minutes_ago", n).into_owned(),
        Ago::Hours(n) => tn!("home.hours_ago", n).into_owned(),
        Ago::Yesterday => t!("home.yesterday").into_owned(),
        Ago::Days(n) => tn!("home.days_ago", n).into_owned(),
        Ago::Date => date(at(checked)),
    };
    t!("update.last_checked", when = when).into_owned()
}

fn release_version(state: &UpdateState) -> String {
    match state {
        UpdateState::Available(r)
        | UpdateState::Downloading(r, ..)
        | UpdateState::Ready(r, _)
        | UpdateState::Canceled(r, _) => r.version.clone(),
        _ => String::new(),
    }
}

/// Opens a URL in the default browser on a background thread. Tests record it instead
/// ([`opened_urls_for_test`]).
pub(crate) fn open_url(url: &str, cx: &mut App) {
    if url.is_empty() {
        return;
    }
    #[cfg(test)]
    cx.default_global::<OpenedUrls>().0.push(url.to_owned());
    #[cfg(all(not(test), windows))]
    {
        let _ = cx;
        let url = url.to_string();
        crate::explorer::spawn_thread("open-url", move || {
            let _ = std::process::Command::new("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", &url])
                .spawn();
        });
    }
    // Elsewhere the platform's own way: on Linux the desktop portal's OpenURI, else xdg-open.
    #[cfg(all(not(test), not(windows)))]
    cx.open_url(url);
}

/// The URLs [`open_url`] was asked to open, in order (tests open no browser).
#[cfg(test)]
#[derive(Default)]
struct OpenedUrls(Vec<String>);

#[cfg(test)]
impl gpui::Global for OpenedUrls {}

#[cfg(test)]
pub(crate) fn opened_urls_for_test(cx: &App) -> Vec<String> {
    cx.try_global::<OpenedUrls>()
        .map_or_default(|o| o.0.clone())
}

fn row(
    title: Cow<'static, str>,
    desc: Option<Cow<'static, str>>,
    control: AnyElement,
) -> AnyElement {
    // The control on the right is named after the row for screen readers (#322).
    let a11y = crate::a11y::active();
    let spoken = desc.as_ref().map(|d| SharedString::from(d.to_string()));
    div()
        .flex()
        .items_center()
        .gap(theme::s_12())
        .when(a11y, |d| {
            d.child(crate::a11y::described_scope(
                SharedString::from(title.to_string()),
                spoken,
            ))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .child(div().text_size(theme::fs_14()).child(title.into_owned()))
                .children(desc.map(|d| {
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .child(d.into_owned())
                })),
        )
        .child(div().flex_none().child(control))
        .when(a11y, |d| d.child(crate::a11y::end_label_scope()))
        .into_any_element()
}

fn status_line(
    icon: Icon,
    color: gpui::Rgba,
    text: String,
    action: Option<AnyElement>,
) -> AnyElement {
    // A status a screen reader reads when it changes ("Checking", then "Arke is up to date"), and
    // a Tab stop, so it can be read again (#322). Only one shows at a time.
    div()
        .id("update-status")
        .debug_selector(|| "update-status".to_owned())
        .a11y_live(gpui::Role::Status, text.clone())
        .key_stop()
        .min_h(crate::theme::scaled_px(40.))
        .px(theme::s_12())
        .py(theme::s_8())
        .flex()
        .items_center()
        .gap(theme::s_8())
        .rounded(theme::r_8())
        .bg(theme::wash())
        .child(
            svg()
                .path(icon.path())
                .flex_none()
                .size(theme::icon_sm())
                .text_color(color),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme::fs_12())
                .child(SharedString::from(text)),
        )
        .children(action)
        .into_any_element()
}

pub(super) fn button(
    id: &'static str,
    label: Cow<'static, str>,
    primary: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    use crate::components::{Button, ButtonVariant};
    let label = SharedString::from(label.into_owned());
    Button::new(id, label.clone())
        .variant(if primary {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Standard
        })
        .into_div()
        .debug_selector(move || id.to_owned())
        .a11y_lazy(gpui::Role::Button, || label.to_string())
        .key_stop()
        .on_click(on_click)
        .into_any_element()
}

/// "Update available" badge next to the sidebar Settings entry. For an update downloaded in the
/// background it is the one place that says so: "Restart to update", which restarts on click.
pub(super) fn sidebar_badge(cx: &App) -> Option<AnyElement> {
    if !UpdateState::has_news(cx) {
        return None;
    }
    let badge = div()
        .ml_auto()
        .mr(theme::s_8())
        .px(theme::s_6())
        .h(theme::s_20())
        .flex()
        .items_center()
        .rounded(theme::R_FULL)
        .bg(theme::signal_wash())
        .text_size(theme::fs_12())
        .text_color(theme::text());
    if !crate::update_quiet::ready_quietly(cx) {
        return Some(
            badge
                .child(t!("update.badge").to_string())
                .into_any_element(),
        );
    }
    let label = if crate::update_quiet::restart_waiting(cx) {
        t!("update.restart_after_ops")
    } else {
        t!("update.ready_short")
    };
    Some(
        badge
            .id("update-badge-restart")
            .debug_selector(|| "update-badge-restart".to_owned())
            .a11y_lazy(gpui::Role::Button, {
                let label = label.to_string();
                move || label
            })
            .cursor_pointer()
            .hover(|s| s.bg(theme::signal()).text_color(theme::on_signal()))
            .child(label.into_owned())
            .on_click(|_, _, cx| {
                cx.stop_propagation();
                crate::update_quiet::restart_now(cx);
            })
            .into_any_element(),
    )
}

/// Corner card for a new version found by the check (automatic or by hand), with What's new
/// and Download; then the download's progress and Restart. Closing it hides it until a newer
/// version comes (`update_dismissed`); the sidebar badge and Settings › About stay.
pub(super) fn update_notice(cx: &mut Context<Workspace>) -> Option<AnyElement> {
    // A background download says nothing while it runs, and once ready only the sidebar badge.
    if update::package_manager().is_some()
        || crate::update_quiet::hidden(cx)
        || crate::update_quiet::ready_quietly(cx)
    {
        return None;
    }
    let state = UpdateState::get(cx);
    let release = match &state {
        UpdateState::Available(r)
        | UpdateState::Downloading(r, ..)
        | UpdateState::Ready(r, _)
        | UpdateState::Canceled(r, _) => r.clone(),
        _ => return None,
    };
    let dismissed = crate::settings::SettingsStore::global(cx)
        .read(cx)
        .settings
        .update_dismissed
        .clone();
    if dismissed.as_deref() == Some(release.version.as_str()) {
        return None;
    }
    let body = match &state {
        UpdateState::Downloading(r, got, total) => downloading_text(&r.version, *got, *total),
        UpdateState::Ready(r, _) => t!("update.ready", version = r.version).into_owned(),
        UpdateState::Canceled(r, _) => t!("update.canceled", version = r.version).into_owned(),
        _ => t!("update.notice_body").into_owned(),
    };
    let workspace = cx.weak_entity();
    let actions = match state {
        UpdateState::Available(release) => {
            let notes = release.clone();
            vec![
                button(
                    "update-notice-notes",
                    t!("update.notes"),
                    false,
                    move |_, window, cx| {
                        let notes = notes.clone();
                        let _ = workspace.update(cx, |ws, cx| {
                            ws.open_whats_new(
                                super::whats_new_page::Mode::Available(notes),
                                window,
                                cx,
                            );
                        });
                    },
                ),
                button(
                    "update-notice-install",
                    t!("update.install"),
                    true,
                    move |_, _, cx| update::start_download(release.clone(), cx),
                ),
            ]
        }
        UpdateState::Ready(_, exe) => vec![button(
            "update-notice-restart",
            t!("update.restart"),
            true,
            move |_, _, cx| update::restart(&exe, cx),
        )],
        UpdateState::Canceled(_, exe) => vec![button(
            "update-notice-retry",
            t!("update.retry"),
            true,
            move |_, _, cx| update::restart(&exe, cx),
        )],
        _ => Vec::new(),
    };
    Some(notice_card(&release.version, body, actions))
}

/// The notice's card: icon, title and text, a close button, and the actions underneath.
fn notice_card(version: &str, body: String, actions: Vec<AnyElement>) -> AnyElement {
    let title = t!("update.available", version = version).into_owned();
    let dismiss = version.to_string();
    let close = crate::components::IconButton::new(
        "update-notice-close",
        Icon::Close,
        t!("palette.hint_close"),
    )
    .size(crate::components::IconButtonSize::Medium)
    .quiet()
    .into_div()
    .on_click(move |_, _, cx| {
        let version = dismiss.clone();
        crate::settings::SettingsStore::global(cx).update(cx, |s, cx| {
            s.update(|st| st.update_dismissed = Some(version), cx);
        });
    });
    crate::motion::corner_card(
        div()
            .id("update-notice")
            .debug_selector(|| "update-notice".to_owned())
            .a11y(gpui::Role::Dialog, title.clone())
            .occlude()
            .w_full()
            .p(theme::s_16())
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .rounded(theme::r_12())
            .bg(theme::overlay())
            .shadow(theme::elev_float())
            .text_size(theme::fs_13())
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(theme::s_12())
                    .child(
                        svg()
                            .path(Icon::Bolt.path())
                            .flex_none()
                            .mt(theme::s_2())
                            .size(theme::icon())
                            .text_color(theme::signal()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(
                                div()
                                    .text_size(theme::fs_14())
                                    .font_weight(theme::FW_STRONG)
                                    .child(title),
                            )
                            .child(div().text_color(theme::text_muted()).child(body)),
                    )
                    .child(close),
            )
            .when(!actions.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(theme::s_8())
                        .children(actions),
                )
            })
            .with_animation("update-notice-appear", crate::motion::enter(), |el, t| {
                crate::motion::slide_in(el, t, 0., crate::motion::SLIDE)
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A found version reads as one line that fills in as it downloads; without a size there is
    /// no percent to show.
    #[test]
    fn the_background_download_line_shows_a_percent() {
        let line = |got, total| found_downloading_text("0.11.2", got, total);
        assert_eq!(
            line(43, 100),
            t!("update.found_downloading", version = "0.11.2", percent = 43)
        );
        assert_eq!(
            line(0, 100),
            t!("update.found_downloading", version = "0.11.2", percent = 0)
        );
        assert_eq!(
            line(120, 100),
            t!(
                "update.found_downloading",
                version = "0.11.2",
                percent = 100
            ),
            "never over 100"
        );
        assert_eq!(
            line(5, 0),
            t!("update.found_downloading_start", version = "0.11.2")
        );
        assert!(line(43, 100).contains("0.11.2") && line(43, 100).contains("43"));
    }

    #[test]
    fn last_checked_reads_relative_then_a_date() {
        let now = 1_796_000_000;
        let said = |ago: u64| last_checked_text(now - ago, now, |_| "12/3".to_owned());
        let line = |when: String| t!("update.last_checked", when = when).into_owned();
        assert_eq!(said(10), line(t!("home.just_now").into_owned()));
        assert_eq!(said(5 * 60), line(tn!("home.minutes_ago", 5).into_owned()));
        assert_eq!(said(3 * 3600), line(tn!("home.hours_ago", 3).into_owned()));
        assert_eq!(said(3 * 86_400), line(tn!("home.days_ago", 3).into_owned()));
        assert_eq!(said(8 * 86_400), line("12/3".to_owned()));
    }
}
