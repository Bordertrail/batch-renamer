mod rename;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};
use objc2_foundation::NSString;
use rename::{Mode, Plan, Rules, build_plan, display_name, execute};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::{CStr, OsStr};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::thread;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use wry::{DragDropEvent, WebView, WebViewBuilder};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Ready,
    PickFiles,
    PickFolders,
    PickDestination,
    ResetDestination,
    Remove { index: usize },
    Clear,
    Preview { id: u64, rules: Rules },
    ShowPage { id: u64, page: usize },
    Apply { id: u64 },
    Reveal,
}

struct Request {
    id: u64,
    inputs: Vec<PathBuf>,
    destination: Option<PathBuf>,
    rules: Rules,
}

impl Request {
    fn build(&self) -> Result<Plan, String> {
        build_plan(&self.inputs, self.destination.as_deref(), &self.rules)
    }
}

enum UiEvent {
    Action(Action),
    Drag(bool),
    Drop(Vec<PathBuf>),
    Previewed(Request, Result<Plan, String>),
    Applied(Request, Plan, Result<(), String>),
}

enum Work {
    Preview(Request),
    Apply(Request, Plan),
}

fn start_worker(proxy: EventLoopProxy<UiEvent>) -> Sender<Work> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut queued = None;
        while let Some(work) = queued.take().or_else(|| receiver.recv().ok()) {
            let result = match work {
                Work::Preview(mut request) => {
                    // Edits can arrive faster than a large directory scan. Only scan the newest queued request.
                    while let Ok(work) = receiver.try_recv() {
                        match work {
                            Work::Preview(next) => request = next,
                            apply @ Work::Apply(..) => {
                                queued = Some(apply);
                                break;
                            }
                        }
                    }
                    let result = request.build();
                    proxy.send_event(UiEvent::Previewed(request, result))
                }
                Work::Apply(request, plan) => {
                    let result = request.build().and_then(|fresh| {
                        if fresh != plan {
                            return Err("文件列表或源文件已变化，请重新预览。".into());
                        }
                        execute(&plan)
                    });
                    proxy.send_event(UiEvent::Applied(request, plan, result))
                }
            };
            if result.is_err() {
                break;
            }
        }
    });
    sender
}

#[derive(Default)]
struct App {
    inputs: Vec<PathBuf>,
    destination: Option<PathBuf>,
    latest: Option<u64>,
    preview: Option<(Request, Plan)>,
    last_output: Option<PathBuf>,
    applying: bool,
}

impl App {
    fn send_state(&self, webview: &WebView) {
        let items: Vec<_> = self
            .inputs
            .iter()
            .map(|path| {
                json!({
                    "name": display_name(path),
                    "path": path.display().to_string(),
                    "folder": fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()),
                })
            })
            .collect();
        let default_destination = self
            .inputs
            .first()
            .map(|path| path.parent().unwrap_or(path));
        let destination = self
            .destination
            .as_deref()
            .or(default_destination)
            .map(|path| path.display().to_string());
        send(
            webview,
            json!({
                "type": "state",
                "items": items,
                "destination": destination,
                "customDestination": self.destination.is_some(),
            }),
        );
    }

    fn changed(&mut self, webview: &WebView) {
        self.latest = None;
        self.preview = None;
        self.send_state(webview);
    }

    fn add(&mut self, paths: Vec<PathBuf>, webview: &WebView) {
        let start_count = self.inputs.len();
        for path in paths {
            let path = if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_symlink()) {
                fs::canonicalize(&path).unwrap_or(path)
            } else {
                path
            };
            if !self.inputs.contains(&path) {
                self.inputs.push(path);
            }
        }
        if self.inputs.len() != start_count {
            self.changed(webview);
        }
    }

    fn show_preview(&self, webview: &WebView, id: u64, page: usize) {
        if let Some((request, plan)) = &self.preview
            && request.id == id
        {
            send(
                webview,
                json!({ "type": "preview", "id": id, "data": plan.preview(page) }),
            );
        }
    }

    fn handle_action(&mut self, webview: &WebView, worker: &Sender<Work>, action: Action) {
        if self.applying {
            return;
        }
        match action {
            Action::Ready => self.send_state(webview),
            Action::PickFiles => self.add(pick(false, false), webview),
            Action::PickFolders => self.add(pick(true, false), webview),
            Action::PickDestination => {
                if let Some(path) = pick(true, true).into_iter().next() {
                    self.destination = Some(path);
                    self.changed(webview);
                }
            }
            Action::ResetDestination => {
                self.destination = None;
                self.changed(webview);
            }
            Action::Remove { index } => {
                if index < self.inputs.len() {
                    self.inputs.remove(index);
                    self.changed(webview);
                }
            }
            Action::Clear => {
                self.inputs.clear();
                self.changed(webview);
            }
            Action::Preview { id, rules } => {
                self.latest = Some(id);
                self.preview = None;
                let request = Request {
                    id,
                    inputs: self.inputs.clone(),
                    destination: self.destination.clone(),
                    rules,
                };
                if worker.send(Work::Preview(request)).is_err() {
                    send(
                        webview,
                        json!({"type": "preview_error", "id": id, "message": "无法预览，请重新打开应用。"}),
                    );
                }
            }
            Action::ShowPage { id, page } => self.show_preview(webview, id, page),
            Action::Apply { id } => {
                if self.latest == Some(id)
                    && let Some((request, plan)) = self.preview.take()
                    && request.id == id
                    && !plan.entries.is_empty()
                {
                    self.applying = worker.send(Work::Apply(request, plan)).is_ok();
                    if !self.applying {
                        send(
                            webview,
                            json!({"type": "apply_error", "message": "无法开始处理，请重新打开应用。"}),
                        );
                    }
                } else {
                    send(
                        webview,
                        json!({"type": "apply_error", "message": "预览已失效，请重新预览。"}),
                    );
                }
            }
            Action::Reveal => {
                if let Some(path) = &self.last_output
                    && let Err(error) = Command::new("/usr/bin/open").arg(path).spawn()
                {
                    send(
                        webview,
                        json!({"type": "notice", "message": format!("无法打开结果文件夹：{error}")}),
                    );
                }
            }
        }
    }

    fn applied(
        &mut self,
        webview: &WebView,
        request: Request,
        plan: Plan,
        result: Result<(), String>,
    ) {
        self.applying = false;
        self.latest = None;
        if let Err(message) = result {
            send(webview, json!({"type": "apply_error", "message": message}));
            return;
        }
        if request.rules.mode == Mode::InPlace {
            let updates: std::collections::HashMap<&Path, &Path> = plan
                .entries
                .iter()
                .map(|entry| (entry.source.as_path(), entry.target.as_path()))
                .collect();
            for path in &mut self.inputs {
                if let Some(target) = updates.get(path.as_path()) {
                    *path = target.to_path_buf();
                }
            }
        }
        let preview = plan.preview(0);
        self.last_output = plan.output.clone();
        self.send_state(webview);
        send(
            webview,
            json!({
                "type": "applied",
                "count": if request.rules.mode == Mode::Copy { preview.count } else { preview.changes },
                "output": plan.output.as_ref().map(|path| path.display().to_string()),
            }),
        );
        self.preview = Some((request, plan));
    }
}

fn pick(folders: bool, output: bool) -> Vec<PathBuf> {
    let panel = NSOpenPanel::openPanel(MainThreadMarker::new().expect("on the main thread"));
    panel.setResolvesAliases(false);
    panel.setCanChooseDirectories(folders);
    panel.setCanChooseFiles(!folders);
    panel.setAllowsMultipleSelection(!output);
    panel.setCanCreateDirectories(output);
    panel.setTreatsFilePackagesAsDirectories(false);
    panel.setPrompt(Some(&NSString::from_str(if output {
        "选择输出位置"
    } else {
        "添加"
    })));
    if panel.runModal() != NSModalResponseOK {
        return Vec::new();
    }
    panel
        .URLs()
        .iter()
        .map(|url| {
            // The URL owns the file system representation until it is copied into the PathBuf.
            let bytes = unsafe { CStr::from_ptr(url.fileSystemRepresentation().as_ptr()) };
            PathBuf::from(OsStr::from_bytes(bytes.to_bytes()))
        })
        .collect()
}

fn send(webview: &WebView, payload: Value) {
    if let Err(error) = webview.evaluate_script(&format!("window.receiveFromApp({payload})")) {
        eprintln!("WebView: {error}");
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let window = tao::window::WindowBuilder::new()
        .with_title("文件批量处理器")
        .with_inner_size(LogicalSize::new(1140, 820))
        .with_min_inner_size(LogicalSize::new(720, 580))
        .build(&event_loop)?;
    let worker = start_worker(event_loop.create_proxy());
    let ipc = event_loop.create_proxy();
    let drag = event_loop.create_proxy();
    let html = include_str!("../ui/index.html")
        .replace("/* APP_CSS */", include_str!("../ui/app.css"))
        .replace("/* APP_JS */", include_str!("../ui/app.js"));
    let webview = WebViewBuilder::new()
        .with_html(html)
        .with_navigation_handler(|url| url == "about:blank")
        .with_ipc_handler(move |request| {
            if let Ok(action) = serde_json::from_str(request.body()) {
                let _ = ipc.send_event(UiEvent::Action(action));
            }
        })
        .with_drag_drop_handler(move |event| {
            let event = match event {
                DragDropEvent::Enter { .. } => UiEvent::Drag(true),
                DragDropEvent::Leave => UiEvent::Drag(false),
                DragDropEvent::Drop { paths, .. } => UiEvent::Drop(paths),
                _ => return true,
            };
            let _ = drag.send_event(event);
            true
        })
        .build(&window)?;
    let mut app = App::default();
    event_loop.run(move |event, _, control_flow| {
        let _window = &window;
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } if !app.applying => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(event) => match event {
                UiEvent::Action(action) => app.handle_action(&webview, &worker, action),
                UiEvent::Drag(active) => send(&webview, json!({"type": "drag", "active": active})),
                UiEvent::Drop(paths) => {
                    send(&webview, json!({"type": "drag", "active": false}));
                    if !app.applying {
                        app.add(paths, &webview);
                    }
                }
                UiEvent::Previewed(request, result) if app.latest == Some(request.id) => {
                    let id = request.id;
                    match result {
                        Ok(plan) => {
                            app.preview = Some((request, plan));
                            app.show_preview(&webview, id, 0);
                        }
                        Err(message) => send(
                            &webview,
                            json!({"type": "preview_error", "id": id, "message": message}),
                        ),
                    }
                }
                UiEvent::Applied(request, plan, result) => {
                    app.applied(&webview, request, plan, result)
                }
                _ => {}
            },
            _ => {}
        }
    })
}
