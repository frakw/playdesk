//! A small GPUI app that playdesk can see: every control has an `id`, a `role` and a label.

use gpui::{prelude::*, *};
use playdesk_probe::{DeviceMeta, HubLogSink};

const TASKS: [(&str, &str, &str); 6] = [
    ("Reply to the design review", "Work", "Two open questions about the settings page."),
    ("Water the plants", "Home", "The fern needs less than the others."),
    ("Write the release notes", "Work", "Cover the new filters and the faster start."),
    ("Book train tickets", "Home", "Window seats, morning departure."),
    ("Fix the export button", "Work", "It does nothing when the list is empty."),
    ("Buy coffee", "Home", "Whole beans, not ground."),
];

struct Tasks {
    log: Option<HubLogSink>,
    filter: &'static str,
    open: Option<usize>,
    done: [bool; 6],
}

/// Sends logs to a playdesk-hub if the environment names one. For development builds only
fn hub_log() -> Option<HubLogSink> {
    let var = |k: &str| std::env::var(k).ok();
    let meta = DeviceMeta {
        device_id: var("DEVICE").unwrap_or_else(|| "desktop".into()),
        app: "tasks".into(),
        platform: std::env::consts::OS.into(),
        os_version: String::new(),
        build_commit: String::new(),
    };
    HubLogSink::start(var("PLAYDESK_HUB_URL")?, var("PLAYDESK_HUB_TOKEN")?, meta).ok()
}

impl Render for Tasks {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (line, dim, accent) = (rgb(0x2b303b), rgb(0x8b93a3), rgb(0x4c8dff));
        let count = |f: &str| TASKS.iter().filter(|t| f == "All" || t.1 == f).count();
        let chips = ["All", "Work", "Home"].map(|f| {
            let on = self.filter == f;
            let label = SharedString::from(format!("{f} {}", count(f)));
            div()
                .id(f)
                .role(Role::Button)
                .aria_label(label.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.filter = f;
                    this.open = None;
                    cx.notify();
                }))
                .px_3()
                .py_1()
                .rounded_full()
                .bg(if on { accent } else { line })
                .child(label)
        });
        let rows = TASKS
            .iter()
            .enumerate()
            .filter(|(_, t)| self.filter == "All" || t.1 == self.filter)
            .map(|(i, t)| {
                let done = self.done[i];
                div()
                    .id(("task", i))
                    .role(Role::ListItem)
                    .aria_label(t.0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open = Some(i);
                        cx.notify();
                    }))
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .h(px(38.))
                    .border_b_1()
                    .border_color(line)
                    .when_some(self.open.filter(|o| *o == i), |d, _| d.bg(rgb(0x222a3a)))
                    .child(div().size(px(8.)).rounded_full().bg(if done { rgb(0x4cc38a) } else { line }))
                    .child(div().flex_1().when(done, |d| d.text_color(dim)).child(t.0))
                    .child(div().text_color(dim).text_sm().child(t.1))
            })
            .collect::<Vec<_>>();
        let detail = self.open.map(|i| {
            let done = self.done[i];
            div()
                .p_5()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .id("title")
                        .role(Role::Heading)
                        .aria_label(TASKS[i].0)
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .child(TASKS[i].0),
                )
                .child(
                    div()
                        .id("body")
                        .role(Role::Label)
                        .aria_value(TASKS[i].2)
                        .text_color(dim)
                        .child(TASKS[i].2),
                )
                .child(
                    div()
                        .id("done")
                        .role(Role::CheckBox)
                        .aria_label("Done")
                        .aria_toggled(if done { Toggled::True } else { Toggled::False })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.done[i] ^= true;
                            if let Some(log) = &this.log {
                                log.log("info", "tasks", format!("{}: done = {}", TASKS[i].0, this.done[i]));
                            }
                            cx.notify();
                        }))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size(px(18.))
                                .rounded_sm()
                                .border_1()
                                .border_color(if done { rgb(0x4cc38a) } else { dim })
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(done, |d| d.bg(rgb(0x4cc38a)).text_color(rgb(0x10151d)).text_sm().child("✓")),
                        )
                        .child("Done"),
                )
        });
        div()
            .size_full()
            .flex()
            .bg(rgb(0x14171d))
            .text_color(rgb(0xe3e7ef))
            .text_size(px(15.))
            .child(
                div()
                    .w(px(440.))
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(rgb(0x191d25))
                    .border_r_1()
                    .border_color(line)
                    .child(div().flex().gap_2().p_3().border_b_1().border_color(line).children(chips))
                    .children(rows),
            )
            .child(div().flex_1().children(detail))
    }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Tasks".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(960.), px(286.)), cx))),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|_| Tasks {
                    log: hub_log(),
                    filter: "All",
                    open: None,
                    done: [false; 6],
                })
            },
        )
        .detach();
        cx.activate(true);
    });
}
