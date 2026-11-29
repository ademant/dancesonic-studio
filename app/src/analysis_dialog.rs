//! "Analyse local files" (#11): runs folksentia over the local music folders
//! and shows how far it is. Also runs a job list from folksonic against a
//! local copy of its music folder, for its offline analysis (#12), and
//! fetches that list and uploads the results over folksonic's API (#13).
//!
//! The run belongs to the window, not to the dialog: closing the dialog keeps
//! it going, opening it again shows its progress, and closing the window stops
//! it. Stopping kills the running folksentia processes; results stored so far
//! stay, and the next start continues with what is left.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gtk::prelude::*;
use gtk::{gio, glib};
use studio_core::analysis::api::{
    self as server_api, AnalysisApi, ImportReport, JobQuery, UploadOptions, UploadProgress,
};
use studio_core::analysis::jobs::{self, JobList, JobProgress, JobRun};
use studio_core::analysis::{self, Folksentia, Progress, Selection, Settings, Status};
use studio_core::db::Database;
use studio_core::secrets::{Persistence, SecretVault};
use studio_core::subsonic::{ApiKey, SubsonicClient};

use crate::Services;
use crate::secret_service::SecretService;

/// Called on the main thread when a run ended, with a line for the status
/// bar. The window reloads the library then, so new BPMs show.
pub(crate) type OnFinished = Rc<dyn Fn(&str)>;

/// The client of the connected server, if any; asked each time the dialog
/// looks, so it follows a new connection.
pub(crate) type CurrentClient = Rc<dyn Fn() -> Option<SubsonicClient>>;

/// What a finished run says, given the window's analyses and the outcome.
type Finished<T> = Box<dyn FnOnce(&Rc<Analyses>, &T) -> String>;

/// The analysis runs of one window: at most one at a time, of the library
/// or of a job list.
pub(crate) struct Analyses {
    runtime: Arc<tokio::runtime::Runtime>,
    db: Arc<Database>,
    vault: Arc<SecretVault<SecretService>>,
    client: CurrentClient,
    running: RefCell<Option<tokio::task::AbortHandle>>,
    /// The last progress of the running analysis.
    progress: RefCell<Option<Shown>>,
    /// The job list run being set up; kept while the dialog is closed.
    setup: RefCell<JobSetup>,
    dialog: RefCell<Weak<Dialog>>,
    on_finished: OnFinished,
}

/// Progress as the dialog shows it.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
    fraction: f64,
    text: String,
}

/// What a job list run needs (#12).
#[derive(Default)]
struct JobSetup {
    /// The job list and what it holds, or why it cannot be used.
    list: Option<(ListSource, Result<JobList, String>)>,
    /// The local copy of folksonic's music folder.
    music: Option<PathBuf>,
    /// The result file; an existing one is continued.
    results: Option<PathBuf>,
    size_only: bool,
    /// The result file and size-only choice a dry run last checked (#13).
    /// Uploading needs a check of the same file first.
    checked: Option<(PathBuf, bool)>,
}

/// Where a job list came from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ListSource {
    File(PathBuf),
    /// Fetched from the connected folksonic (#13).
    Server(JobQuery),
}

/// The server side as the dialog last saw it (#13).
#[derive(Clone)]
struct ServerLook {
    client: SubsonicClient,
    /// The key for analysis import in the keyring, or why it could not be
    /// read.
    saved: Result<Option<ApiKey>, String>,
}

impl ServerLook {
    /// The client for folksonic's analysis endpoints, when there is a key.
    fn api(&self) -> Option<AnalysisApi> {
        let saved = self.saved.as_ref().ok().cloned().flatten();
        AnalysisApi::for_client(&self.client, saved)
    }
}

impl Drop for Analyses {
    /// The window is gone: stop the run and its folksentia processes.
    fn drop(&mut self) {
        if let Some(handle) = self.running.get_mut().take() {
            handle.abort();
        }
    }
}

/// What the dialog found when it looked: the settings, the program, and how
/// far the library is analysed.
struct Look {
    settings: Result<Settings, String>,
    tool: Result<Folksentia, String>,
    status: Result<Status, String>,
    /// The local music folders, to offer the first as folksonic's.
    folders: Vec<PathBuf>,
}

struct Dialog {
    window: gtk::Window,
    tool: gtk::Label,
    summary: gtk::Label,
    parallel: gtk::SpinButton,
    retry: gtk::CheckButton,
    newer: gtk::CheckButton,
    start: gtk::Button,
    jobs_file: gtk::Label,
    music: gtk::Label,
    results: gtk::Label,
    size_only: gtk::CheckButton,
    run_jobs: gtk::Button,
    import_help: gtk::Label,
    server_state: gtk::Label,
    key_entry: gtk::PasswordEntry,
    save_key: gtk::Button,
    forget_key: gtk::Button,
    fetch_pending: gtk::Button,
    fetch_all: gtk::Button,
    check_upload: gtk::Button,
    upload: gtk::Button,
    /// Set while a key is saved or jobs are fetched.
    busy: Cell<bool>,
    server: RefCell<Option<ServerLook>>,
    stop: gtk::Button,
    bar: gtk::ProgressBar,
    progress: gtk::Label,
    /// Set while code moves `parallel`, so it does not save.
    updating: Cell<bool>,
    look: RefCell<Option<Look>>,
    owner: Weak<Analyses>,
}

impl Analyses {
    pub(crate) fn new(
        runtime: &Arc<tokio::runtime::Runtime>,
        services: Services,
        client: CurrentClient,
        on_finished: OnFinished,
    ) -> Rc<Self> {
        Rc::new(Self {
            runtime: Arc::clone(runtime),
            db: services.db,
            vault: services.vault,
            client,
            running: RefCell::default(),
            progress: RefCell::default(),
            setup: RefCell::default(),
            dialog: RefCell::default(),
            on_finished,
        })
    }

    /// Shows the dialog over `parent`, or brings the open one to the front.
    pub(crate) fn present(self: &Rc<Self>, parent: &gtk::ApplicationWindow) {
        if let Some(dialog) = self.dialog.borrow().upgrade() {
            dialog.window.present();
            return;
        }
        let dialog = Dialog::build(parent, Rc::downgrade(self));
        *self.dialog.borrow_mut() = Rc::downgrade(&dialog);
        dialog.show_running(self.progress.borrow().as_ref(), self.is_running());
        dialog.refresh();
        dialog.window.present();
    }

    fn is_running(&self) -> bool {
        self.running.borrow().is_some()
    }

    /// Starts analysing the library, unless a run is going on.
    fn start_library(self: &Rc<Self>, tool: Folksentia, selection: Selection, parallel: usize) {
        let (sender, receiver) = async_channel::unbounded::<Progress>();
        let work = analysis::analyse_library(
            Arc::clone(&self.db),
            tool,
            selection,
            parallel,
            move |progress| {
                // The receiver is gone only when the window is.
                let _ = sender.try_send(progress.clone());
            },
        );
        self.start_run(
            work,
            receiver,
            library_shown,
            "The analysis",
            Box::new(|_, progress| finished_text(progress)),
        );
    }

    /// Runs a job list from folksonic (#12), unless a run is going on.
    fn start_jobs(self: &Rc<Self>, tool: Folksentia, list: JobList, run: JobRun) {
        let (sender, receiver) = async_channel::unbounded::<JobProgress>();
        let work = jobs::run(tool, list, run, move |progress| {
            // The receiver is gone only when the window is.
            let _ = sender.try_send(progress.clone());
        });
        // The result file grows: a check of it no longer holds.
        self.setup.borrow_mut().checked = None;
        self.start_run(
            work,
            receiver,
            jobs_shown,
            "The analysis",
            Box::new(|_, progress| jobs_finished_text(progress)),
        );
    }

    /// Checks (dry run) or uploads the result file to folksonic (#13),
    /// unless a run is going on.
    fn start_upload(self: &Rc<Self>, api: AnalysisApi, results: PathBuf, options: UploadOptions) {
        let (sender, receiver) = async_channel::unbounded::<UploadProgress>();
        let file = results.clone();
        let work = async move {
            api.upload(&file, options, move |progress| {
                // The receiver is gone only when the window is.
                let _ = sender.try_send(progress.clone());
            })
            .await
        };
        self.start_run(
            work,
            receiver,
            upload_shown,
            if options.dry_run {
                "The check"
            } else {
                "The upload"
            },
            Box::new(move |me, report: &ImportReport| {
                me.setup.borrow_mut().checked =
                    report.dry_run.then_some((results, options.size_only));
                report_text(report)
            }),
        );
    }

    /// Runs `work` on the runtime, shows what `receiver` reports, and tells
    /// the window when it ended.
    fn start_run<P: 'static, T: Send + 'static, E: std::fmt::Display + Send + 'static>(
        self: &Rc<Self>,
        work: impl Future<Output = Result<T, E>> + Send + 'static,
        receiver: async_channel::Receiver<P>,
        shown: fn(&P) -> Shown,
        what: &'static str,
        finished: Finished<T>,
    ) {
        if self.is_running() {
            return;
        }
        let handle = self.runtime.spawn(work);
        *self.running.borrow_mut() = Some(handle.abort_handle());
        *self.progress.borrow_mut() = None;
        self.update_dialog();

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(progress) = receiver.recv().await {
                let Some(me) = weak.upgrade() else { break };
                *me.progress.borrow_mut() = Some(shown(&progress));
                me.update_dialog();
            }
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = handle.await;
            let Some(me) = weak.upgrade() else { return };
            me.running.borrow_mut().take();
            let text = match result {
                Ok(Ok(done)) => finished(&me, &done),
                Ok(Err(error)) => format!("{what} stopped: {error}"),
                Err(error) if error.is_cancelled() => {
                    format!("{what} was stopped. Start it again to continue.")
                }
                Err(error) => format!("{what} stopped: {error}"),
            };
            me.update_dialog();
            if let Some(dialog) = me.dialog.borrow().upgrade() {
                dialog.progress.set_text(&text);
                dialog.refresh();
            }
            (me.on_finished)(&text);
        });
    }

    /// Stops the running analysis; its folksentia processes are killed.
    fn stop(&self) {
        if let Some(handle) = self.running.borrow().as_ref() {
            handle.abort();
        }
    }

    fn update_dialog(&self) {
        if let Some(dialog) = self.dialog.borrow().upgrade() {
            dialog.show_running(self.progress.borrow().as_ref(), self.is_running());
        }
    }
}

impl Dialog {
    fn build(parent: &gtk::ApplicationWindow, owner: Weak<Analyses>) -> Rc<Self> {
        let window = gtk::Window::builder()
            .transient_for(parent)
            .title("Analyse local files")
            .default_width(560)
            .build();
        let intro = gtk::Label::builder()
            .label(
                "folksentia finds tempo, beats and bars, key, loudness, ReplayGain, silence, \
                 the waveform and a fingerprint of the files in your music folders. \
                 It runs in the background at the lowest priority; you can close this window.",
            )
            .wrap(true)
            .xalign(0.0)
            .build();
        let tool = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();
        let choose = gtk::Button::with_label("Choose program…");
        choose.set_tooltip_text(Some("Use a folksentia program that is not on the PATH"));
        let search = gtk::Button::with_label("Look for it");
        search.set_tooltip_text(Some("Find folksentia on the PATH again"));
        let tool_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tool_buttons.append(&choose);
        tool_buttons.append(&search);

        let parallel = gtk::SpinButton::with_range(1.0, f64::from(analysis::MAX_PARALLEL), 1.0);
        parallel.update_property(&[gtk::accessible::Property::Label(
            "folksentia programs at a time",
        )]);
        let parallel_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        parallel_row.append(&gtk::Label::new(Some("Files at a time:")));
        parallel_row.append(&parallel);
        parallel_row.append(&gtk::Label::new(Some("(about 1 GB of memory each)")));

        let summary = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let retry = gtk::CheckButton::with_label("Try failed files again");
        let newer =
            gtk::CheckButton::with_label("Analyse again what another folksentia version analysed");
        let bar = gtk::ProgressBar::new();
        let progress = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        let start = gtk::Button::with_label("Analyse");
        start.set_halign(gtk::Align::End);

        // Offline analysis for folksonic (#12).
        let offline_intro = gtk::Label::builder()
            .label(
                "folksonic can have its library analysed on this computer. Get the job list \
                 from the server below, or export it there with \
                 tinysonic analysis export -c /etc/tinysonic/tinysonic.toml -all -out jobs.json \
                 and open it here. Studio runs it against your copy of the server's music \
                 folder and writes results.jsonl for the server to import.",
            )
            .wrap(true)
            .xalign(0.0)
            .selectable(true)
            .build();
        // Over folksonic's API (#13).
        let server_state = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        let key_entry = gtk::PasswordEntry::builder()
            .show_peek_icon(true)
            .hexpand(true)
            .placeholder_text("API key allowed to import analysis")
            .build();
        key_entry.update_property(&[gtk::accessible::Property::Label(
            "API key allowed to import analysis",
        )]);
        let save_key = gtk::Button::with_label("Save key");
        let forget_key = gtk::Button::with_label("Forget key");
        let key_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        key_row.append(&key_entry);
        key_row.append(&save_key);
        key_row.append(&forget_key);
        let fetch_pending = gtk::Button::with_label("Get pending jobs");
        fetch_pending.set_tooltip_text(Some(
            "Fetch the songs folksentia has not analysed yet from folksonic",
        ));
        let fetch_all = gtk::Button::with_label("Get all jobs");
        fetch_all.set_tooltip_text(Some("Fetch every song from folksonic"));
        let fetch_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        fetch_row.set_halign(gtk::Align::End);
        fetch_row.append(&fetch_pending);
        fetch_row.append(&fetch_all);
        let check_upload = gtk::Button::with_label("Check upload");
        check_upload.set_tooltip_text(Some(
            "Send the result file to folksonic as a dry run: it reports what would change \
             and stores nothing",
        ));
        let upload = gtk::Button::with_label("Upload results");
        upload.set_tooltip_text(Some(
            "Store the checked result file on folksonic. Check it first.",
        ));
        let upload_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        upload_row.set_halign(gtk::Align::End);
        upload_row.append(&check_upload);
        upload_row.append(&upload);

        let path_label = || {
            gtk::Label::builder()
                .xalign(0.0)
                .hexpand(true)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .build()
        };
        let jobs_file = path_label();
        let music = path_label();
        let results = path_label();
        let open_jobs = gtk::Button::with_label("Open…");
        open_jobs.update_property(&[gtk::accessible::Property::Label("Open a job list")]);
        let choose_music = gtk::Button::with_label("Choose…");
        choose_music.update_property(&[gtk::accessible::Property::Label(
            "Choose the copy of the music folder",
        )]);
        let choose_results = gtk::Button::with_label("Choose…");
        choose_results
            .update_property(&[gtk::accessible::Property::Label("Choose the result file")]);
        let grid = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(6)
            .build();
        for (row, (name, label, button)) in [
            ("Job list", &jobs_file, &open_jobs),
            ("Music folder", &music, &choose_music),
            ("Result file", &results, &choose_results),
        ]
        .into_iter()
        .enumerate()
        {
            let row = i32::try_from(row).unwrap_or(0);
            let name = gtk::Label::builder()
                .label(name)
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build();
            button.set_valign(gtk::Align::Center);
            grid.attach(&name, 0, row, 1, 1);
            grid.attach(label, 1, row, 1, 1);
            grid.attach(button, 2, row, 1, 1);
        }
        let size_only = gtk::CheckButton::with_label(
            "Compare sizes only (for a copy that did not keep modification times)",
        );
        let run_jobs = gtk::Button::with_label("Run job list");
        run_jobs.set_halign(gtk::Align::End);
        let import_help = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .build();

        let stop = gtk::Button::with_label("Stop");
        let close = gtk::Button::with_label("Close");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&stop);
        buttons.append(&close);

        let heading = |text: &str| {
            gtk::Label::builder()
                .label(text)
                .css_classes(["heading"])
                .xalign(0.0)
                .build()
        };
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        body.append(&intro);
        body.append(&heading("Program"));
        body.append(&tool);
        body.append(&tool_buttons);
        body.append(&parallel_row);
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        body.append(&heading("Local files"));
        body.append(&summary);
        body.append(&retry);
        body.append(&newer);
        body.append(&start);
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        body.append(&heading("Job list from folksonic"));
        body.append(&offline_intro);
        body.append(&server_state);
        body.append(&key_row);
        body.append(&fetch_row);
        body.append(&grid);
        body.append(&size_only);
        body.append(&run_jobs);
        body.append(&import_help);
        body.append(&upload_row);
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        body.append(&bar);
        body.append(&progress);
        body.append(&buttons);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&body)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(760)
            .build();
        window.set_child(Some(&scroll));

        let dialog = Rc::new(Self {
            window,
            tool,
            summary,
            parallel,
            retry,
            newer,
            start,
            jobs_file,
            music,
            results,
            size_only,
            run_jobs,
            import_help,
            server_state,
            key_entry,
            save_key,
            forget_key,
            fetch_pending,
            fetch_all,
            check_upload,
            upload,
            busy: Cell::new(false),
            server: RefCell::default(),
            stop,
            bar,
            progress,
            updating: Cell::new(false),
            look: RefCell::default(),
            owner,
        });
        {
            let window = dialog.window.clone();
            close.connect_clicked(move |_| window.close());
        }
        let weak = Rc::downgrade(&dialog);
        dialog.start.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.start();
            }
        });
        let weak = Rc::downgrade(&dialog);
        open_jobs.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.choose_jobs();
            }
        });
        let weak = Rc::downgrade(&dialog);
        choose_music.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.choose_music();
            }
        });
        let weak = Rc::downgrade(&dialog);
        choose_results.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.choose_results();
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.size_only.connect_toggled(move |check| {
            let Some(me) = weak.upgrade() else { return };
            if let Some(owner) = me.owner.upgrade() {
                owner.setup.borrow_mut().size_only = check.is_active();
            }
            me.show_setup();
        });
        let weak = Rc::downgrade(&dialog);
        dialog.run_jobs.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.start_jobs();
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.key_entry.connect_changed(move |_| {
            if let Some(me) = weak.upgrade() {
                me.update_start();
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.key_entry.connect_activate(move |_| {
            if let Some(me) = weak.upgrade() {
                me.save_key();
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.save_key.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.save_key();
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.forget_key.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.forget_key();
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.fetch_pending.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.fetch_jobs(JobQuery::Pending);
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.fetch_all.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.fetch_jobs(JobQuery::All);
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.check_upload.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.upload(true);
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.upload.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.upload(false);
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.stop.connect_clicked(move |_| {
            if let Some(owner) = weak.upgrade().and_then(|me| me.owner.upgrade()) {
                owner.stop();
            }
        });
        let weak = Rc::downgrade(&dialog);
        choose.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.choose_program();
            }
        });
        let weak = Rc::downgrade(&dialog);
        search.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.save(|s| s.folksentia = None);
            }
        });
        let weak = Rc::downgrade(&dialog);
        dialog.parallel.connect_value_changed(move |spin| {
            let Some(me) = weak.upgrade() else { return };
            if !me.updating.get() {
                let n = u8::try_from(spin.value_as_int()).unwrap_or(1);
                me.save(move |s| s.parallel = n);
            }
        });
        // The window holds the dialog state until it closes.
        {
            let keep = RefCell::new(Some(Rc::clone(&dialog)));
            dialog.window.connect_destroy(move |_| {
                keep.borrow_mut().take();
            });
        }
        dialog
    }

    /// Runs `work` on the runtime and `done` on the main thread afterwards.
    fn spawn<T: Send + 'static>(
        self: &Rc<Self>,
        work: impl Future<Output = T> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let handle = owner.runtime.spawn(work);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let (Ok(value), Some(me)) = (handle.await, weak.upgrade()) {
                done(&me, value);
            }
        });
    }

    /// Looks for folksentia and counts what is analysed.
    fn refresh(self: &Rc<Self>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        self.start.set_sensitive(false);
        self.run_jobs.set_sensitive(false);
        self.tool.set_text("Looking for folksentia…");
        self.spawn(look(Arc::clone(&owner.db)), |me, look| {
            me.show_look(&look);
            if let Some(owner) = me.owner.upgrade() {
                let mut setup = owner.setup.borrow_mut();
                if setup.music.is_none() {
                    setup.music = look.folders.first().cloned();
                }
            }
            *me.look.borrow_mut() = Some(look);
            me.show_setup();
        });
        self.look_at_server();
    }

    /// Finds the connected server and the key for analysis import (#13).
    fn look_at_server(self: &Rc<Self>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let Some(client) = (owner.client)() else {
            *self.server.borrow_mut() = None;
            self.show_server();
            return;
        };
        let vault = Arc::clone(&owner.vault);
        let server = client.server().clone();
        self.spawn(
            async move {
                server_api::saved_key(&vault, &server)
                    .await
                    .map_err(|e| e.to_string())
            },
            move |me, saved| {
                *me.server.borrow_mut() = Some(ServerLook { client, saved });
                me.show_server();
            },
        );
    }

    /// Says which key the server calls use.
    fn show_server(&self) {
        let session_only = self.owner.upgrade().is_some_and(|owner| {
            matches!(owner.vault.persistence(), Persistence::SessionOnly { .. })
        });
        let text = server_text(self.server.borrow().as_ref(), session_only);
        self.server_state.set_text(&text);
        self.update_start();
    }

    fn show_look(&self, look: &Look) {
        self.tool.set_text(&match &look.tool {
            Ok(tool) => format!("folksentia {} ({})", tool.version(), tool.path().display()),
            Err(error) => error.clone(),
        });
        if let Ok(settings) = &look.settings {
            self.updating.set(true);
            self.parallel.set_value(f64::from(settings.parallel));
            self.updating.set(false);
        }
        self.summary.set_text(&match &look.status {
            Ok(status) => status_text(status),
            Err(error) => format!("The library could not be read: {error}"),
        });
    }

    /// "Analyse" can start when folksentia was found and nothing runs; "Run
    /// job list" also needs a usable list, a folder and a result file.
    fn update_start(&self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let running = owner.is_running();
        let ready = self
            .look
            .borrow()
            .as_ref()
            .is_some_and(|l| l.tool.is_ok() && l.settings.is_ok());
        let setup = owner.setup.borrow();
        let jobs_ready = matches!(setup.list, Some((_, Ok(_))))
            && setup.music.is_some()
            && setup.results.is_some();
        self.start.set_sensitive(ready && !running);
        self.run_jobs.set_sensitive(ready && jobs_ready && !running);
        self.stop.set_sensitive(running);

        let server = self.server.borrow();
        let connected = server.is_some();
        let has_api = server.as_ref().is_some_and(|s| s.api().is_some());
        let saved = server
            .as_ref()
            .is_some_and(|s| matches!(s.saved, Ok(Some(_))));
        let idle = !running && !self.busy.get();
        let typed = !self.key_entry.text().trim().is_empty();
        self.key_entry.set_sensitive(connected && !self.busy.get());
        self.save_key
            .set_sensitive(connected && typed && !self.busy.get());
        self.forget_key.set_sensitive(saved && !self.busy.get());
        self.fetch_pending.set_sensitive(has_api && idle);
        self.fetch_all.set_sensitive(has_api && idle);
        let results = setup.results.clone();
        self.check_upload
            .set_sensitive(has_api && idle && results.is_some());
        let checked =
            results.is_some_and(|r| setup.checked.as_ref() == Some(&(r, setup.size_only)));
        self.upload.set_sensitive(has_api && idle && checked);
    }

    /// Keeps the typed key in the keyring as the key for analysis import.
    fn save_key(self: &Rc<Self>) {
        let (Some(owner), Some(look)) = (self.owner.upgrade(), self.server.borrow().clone()) else {
            return;
        };
        let typed = self.key_entry.text().trim().to_owned();
        let key = match ApiKey::new(typed) {
            Ok(key) => key,
            Err(error) => {
                self.server_state
                    .set_text(&format!("This key cannot be used: {error}."));
                return;
            }
        };
        self.key_entry.set_text("");
        self.busy.set(true);
        self.update_start();
        let vault = Arc::clone(&owner.vault);
        let server = look.client.server().clone();
        self.spawn(
            async move {
                server_api::save_key(&vault, &server, &key)
                    .await
                    .map_err(|e| e.to_string())
            },
            |me, result| {
                me.busy.set(false);
                if let Err(error) = result {
                    me.server_state
                        .set_text(&format!("The key could not be saved: {error}"));
                    me.update_start();
                    return;
                }
                me.look_at_server();
            },
        );
    }

    /// Removes the key for analysis import from the keyring.
    fn forget_key(self: &Rc<Self>) {
        let (Some(owner), Some(look)) = (self.owner.upgrade(), self.server.borrow().clone()) else {
            return;
        };
        self.busy.set(true);
        self.update_start();
        let vault = Arc::clone(&owner.vault);
        let server = look.client.server().clone();
        self.spawn(
            async move {
                server_api::forget_key(&vault, &server)
                    .await
                    .map_err(|e| e.to_string())
            },
            |me, result| {
                me.busy.set(false);
                if let Err(error) = result {
                    me.server_state
                        .set_text(&format!("The key could not be removed: {error}"));
                    me.update_start();
                    return;
                }
                me.look_at_server();
            },
        );
    }

    /// Fetches a job list from folksonic. A result file in Studio's data
    /// folder is offered when none is chosen.
    fn fetch_jobs(self: &Rc<Self>, query: JobQuery) {
        let Some(api) = self.server.borrow().as_ref().and_then(ServerLook::api) else {
            return;
        };
        self.busy.set(true);
        self.jobs_file.set_text("Fetching from folksonic…");
        self.update_start();
        self.spawn(
            async move { api.jobs(query).await.map_err(|e| e.to_string()) },
            move |me, list| {
                me.busy.set(false);
                if let Some(owner) = me.owner.upgrade() {
                    let mut setup = owner.setup.borrow_mut();
                    if setup.results.is_none() {
                        setup.results = Some(default_results());
                    }
                    setup.list = Some((ListSource::Server(query), list));
                }
                me.show_setup();
            },
        );
    }

    /// Checks (dry run) or uploads the result file.
    fn upload(self: &Rc<Self>, dry_run: bool) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let Some(api) = self.server.borrow().as_ref().and_then(ServerLook::api) else {
            return;
        };
        let (results, size_only) = {
            let setup = owner.setup.borrow();
            let Some(results) = setup.results.clone() else {
                return;
            };
            (results, setup.size_only)
        };
        owner.start_upload(api, results, UploadOptions { dry_run, size_only });
    }

    /// Shows the job list run as it is set up.
    fn show_setup(&self) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        {
            let setup = owner.setup.borrow();
            self.jobs_file.set_text(&match &setup.list {
                None => "None yet".to_owned(),
                Some((source, Ok(list))) => list_text(source, list),
                Some((source, Err(error))) => format!("{}: {error}", source_name(source)),
            });
            let shown = |path: &Option<PathBuf>| {
                path.as_ref()
                    .map_or_else(|| "None yet".to_owned(), |p| p.display().to_string())
            };
            self.music.set_text(&shown(&setup.music));
            self.results.set_text(&shown(&setup.results));
            if self.size_only.is_active() != setup.size_only {
                self.size_only.set_active(setup.size_only);
            }
            self.import_help.set_text(&import_text(
                setup.results.as_ref().and_then(|p| p.file_name()),
                setup.size_only,
            ));
        }
        self.update_start();
    }

    fn show_running(&self, progress: Option<&Shown>, running: bool) {
        if let Some(progress) = progress {
            self.bar.set_fraction(progress.fraction);
            if running {
                self.progress.set_text(&progress.text);
            }
        } else if running {
            self.bar.set_fraction(0.0);
            self.progress.set_text("Starting…");
        }
        self.update_start();
    }

    fn start(self: &Rc<Self>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let ready = self.look.borrow().as_ref().and_then(clone_ready);
        let Some((tool, settings)) = ready else {
            return;
        };
        let selection = Selection {
            retry_failed: self.retry.is_active(),
            other_versions: self.newer.is_active(),
        };
        owner.start_library(tool, selection, analysis::parallel_for(settings.parallel));
    }

    fn start_jobs(self: &Rc<Self>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let ready = self.look.borrow().as_ref().and_then(clone_ready);
        let Some((tool, settings)) = ready else {
            return;
        };
        let (list, run) = {
            let setup = owner.setup.borrow();
            let (Some((_, Ok(list))), Some(music), Some(results)) =
                (&setup.list, &setup.music, &setup.results)
            else {
                return;
            };
            let run = JobRun {
                music_root: music.clone(),
                results: results.clone(),
                size_only: setup.size_only,
                parallel: analysis::parallel_for(settings.parallel),
            };
            (list.clone(), run)
        };
        owner.start_jobs(tool, list, run);
    }

    /// Opens a job list and reads it. A result file next to it is offered.
    fn choose_jobs(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Job lists (JSON)"));
        filter.add_pattern("*.json");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let chooser = gtk::FileDialog::builder()
            .title("Open a job list from folksonic")
            .modal(true)
            .filters(&filters)
            .build();
        let weak = Rc::downgrade(self);
        chooser.open(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                let (Some(me), Ok(file)) = (weak.upgrade(), result) else {
                    return;
                };
                let Some(path) = file.path() else {
                    me.jobs_file
                        .set_text("Only a file on this computer can be opened.");
                    return;
                };
                me.jobs_file.set_text("Reading…");
                let read = path.clone();
                me.spawn(
                    async move {
                        tokio::task::spawn_blocking(move || jobs::load(&read))
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r.map_err(|e| e.to_string()))
                    },
                    move |me, list| {
                        if let Some(owner) = me.owner.upgrade() {
                            let mut setup = owner.setup.borrow_mut();
                            if setup.results.is_none() {
                                setup.results = path.parent().map(|dir| dir.join("results.jsonl"));
                            }
                            setup.list = Some((ListSource::File(path), list));
                        }
                        me.show_setup();
                    },
                );
            },
        );
    }

    fn choose_music(self: &Rc<Self>) {
        let chooser = gtk::FileDialog::builder()
            .title("The copy of folksonic's music folder")
            .modal(true)
            .build();
        let weak = Rc::downgrade(self);
        chooser.select_folder(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                let (Some(me), Ok(file)) = (weak.upgrade(), result) else {
                    return;
                };
                if let (Some(path), Some(owner)) = (file.path(), me.owner.upgrade()) {
                    owner.setup.borrow_mut().music = Some(path);
                }
                me.show_setup();
            },
        );
    }

    /// Picks where results go. An existing file is continued, not replaced.
    fn choose_results(self: &Rc<Self>) {
        let chooser = gtk::FileDialog::builder()
            .title("Result file for folksonic")
            .modal(true)
            .initial_name("results.jsonl")
            .accept_label("Choose")
            .build();
        let weak = Rc::downgrade(self);
        chooser.save(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                let (Some(me), Ok(file)) = (weak.upgrade(), result) else {
                    return;
                };
                if let (Some(path), Some(owner)) = (file.path(), me.owner.upgrade()) {
                    owner.setup.borrow_mut().results = Some(path);
                }
                me.show_setup();
            },
        );
    }

    fn choose_program(self: &Rc<Self>) {
        let chooser = gtk::FileDialog::builder()
            .title("Choose the folksentia program")
            .modal(true)
            .build();
        let weak = Rc::downgrade(self);
        chooser.open(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                let (Some(me), Ok(file)) = (weak.upgrade(), result) else {
                    return;
                };
                match file.path() {
                    Some(path) => me.save(move |s| s.folksentia = Some(path)),
                    None => me
                        .tool
                        .set_text("Only a program on this computer can be used."),
                }
            },
        );
    }

    /// Saves the settings with `change` applied, then looks again.
    fn save(self: &Rc<Self>, change: impl FnOnce(&mut Settings)) {
        let (Some(owner), Some(Ok(mut settings))) = (
            self.owner.upgrade(),
            self.look.borrow().as_ref().map(|l| l.settings.clone()),
        ) else {
            return;
        };
        change(&mut settings);
        let db = Arc::clone(&owner.db);
        self.spawn(
            async move {
                tokio::task::spawn_blocking(move || analysis::set_settings(&db, &settings))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()))
            },
            |me, result| {
                if let Err(error) = result {
                    me.tool
                        .set_text(&format!("The setting could not be saved: {error}"));
                    return;
                }
                me.refresh();
            },
        );
    }
}

/// The program and settings, when folksentia was found.
fn clone_ready(look: &Look) -> Option<(Folksentia, Settings)> {
    Some((look.tool.clone().ok()?, look.settings.clone().ok()?))
}

/// Reads the settings, looks for folksentia and counts the analysed tracks.
async fn look(db: Arc<Database>) -> Look {
    let reader_db = Arc::clone(&db);
    let reader = Arc::clone(&db);
    let settings = tokio::task::spawn_blocking(move || {
        analysis::settings(&reader.reader().map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let tool = match &settings {
        Ok(settings) => Folksentia::find(settings.folksentia.as_deref())
            .await
            .map_err(|e| e.to_string()),
        Err(error) => Err(error.clone()),
    };
    let version = tool.as_ref().ok().map(|t| t.version().to_owned());
    let status = tokio::task::spawn_blocking(move || {
        analysis::status(&db.reader().map_err(|e| e.to_string())?, version.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let folders = {
        let db = Arc::clone(&reader_db);
        tokio::task::spawn_blocking(move || {
            let conn = db.reader().ok()?;
            studio_core::local_library::folders(&conn).ok()
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.path)
        .collect()
    };
    Look {
        settings,
        tool,
        status,
        folders,
    }
}

fn status_text(status: &Status) -> String {
    if status.tracks == 0 {
        return "No local files yet. Add a folder under Music folders.".to_owned();
    }
    let mut text = format!(
        "{} of {} files analysed, {} to do",
        status.analysed, status.tracks, status.pending
    );
    if status.failed > 0 {
        text.push_str(&format!(", {} failed", status.failed));
    }
    text.push('.');
    if status.other_version > 0 {
        text.push_str(&format!(
            " {} were analysed by another folksentia version.",
            status.other_version
        ));
    }
    text
}

fn fraction(done: usize, total: usize) -> f64 {
    if total == 0 {
        1.0
    } else {
        done as f64 / total as f64
    }
}

fn library_shown(progress: &Progress) -> Shown {
    Shown {
        fraction: fraction(progress.done, progress.total),
        text: progress_text(progress),
    }
}

fn jobs_shown(progress: &JobProgress) -> Shown {
    Shown {
        fraction: fraction(progress.done, progress.total),
        text: jobs_progress_text(progress),
    }
}

/// Where Studio keeps the results of a job list fetched from folksonic,
/// unless another file is chosen: its own data folder.
fn default_results() -> PathBuf {
    glib::user_data_dir()
        .join("dancesonic-studio")
        .join("analysis-results.jsonl")
}

/// The name of a job list's source.
fn source_name(source: &ListSource) -> String {
    match source {
        ListSource::File(path) => path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
        ListSource::Server(JobQuery::Pending) => "Pending jobs from folksonic".to_owned(),
        ListSource::Server(JobQuery::All) => "All jobs from folksonic".to_owned(),
    }
}

/// Which key the calls to folksonic use, or why there is none.
fn server_text(server: Option<&ServerLook>, session_only: bool) -> String {
    let Some(server) = server else {
        return "Not connected to a server. Connect to folksonic to get the job list and \
                upload the results over its API."
            .to_owned();
    };
    match &server.saved {
        Err(error) => format!("The keyring could not be read: {error}"),
        Ok(Some(_)) if session_only => "Uses the key for analysis import entered here. \
             There is no keyring, so it is kept until Studio closes."
            .to_owned(),
        Ok(Some(_)) => "Uses the key for analysis import saved in the keyring.".to_owned(),
        Ok(None) if server.api().is_some() => "Uses the API key of the connection. If folksonic \
             refuses it, allow analysis import for it on folksonic's account page, or enter \
             the key that has it."
            .to_owned(),
        Ok(None) => "Studio is paired with folksonic as a device, which the analysis API does \
             not accept. On folksonic's account page, create an API key, allow analysis \
             import for it, and enter it here."
            .to_owned(),
    }
}

/// A job list as the dialog lists it.
fn list_text(source: &ListSource, list: &JobList) -> String {
    let name = source_name(source);
    match &list.created {
        Some(created) => format!("{name}: {} tracks, exported {created}", list.jobs.len()),
        None => format!("{name}: {} tracks", list.jobs.len()),
    }
}

/// How to import the result file on the server.
fn import_text(results: Option<&std::ffi::OsStr>, size_only: bool) -> String {
    let file = results.map_or_else(
        || "results.jsonl".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let flag = if size_only { " -size-only" } else { "" };
    format!(
        "Then copy {file} to the server, check it, and store it:\n\
         tinysonic analysis import -c /etc/tinysonic/tinysonic.toml -dry-run{flag} {file}\n\
         tinysonic analysis import -c /etc/tinysonic/tinysonic.toml{flag} {file}\n\
         The check stores nothing. A stopped run continues the same result file.\n\
         Or, connected to folksonic, check and upload it here."
    )
}

fn upload_shown(progress: &UploadProgress) -> Shown {
    let fraction = if progress.total_bytes == 0 {
        1.0
    } else {
        progress.read_bytes as f64 / progress.total_bytes as f64
    };
    Shown {
        fraction,
        text: format!(
            "Sending to folksonic: {} lines in {} batches so far",
            progress.lines, progress.batches
        ),
    }
}

/// Entries of a report shown, the rest counted.
const ENTRIES_SHOWN: usize = 5;

/// What a check or an upload found.
fn report_text(report: &ImportReport) -> String {
    let (title, stored) = if report.dry_run {
        ("Check", "would be stored")
    } else {
        ("Upload", "stored")
    };
    let mut text = format!(
        "{title}: {} lines in {} batches; {} {stored} ({} change a value, {} failed runs)",
        report.lines, report.batches, report.applied, report.changed, report.failed
    );
    let skipped = report.skipped_total();
    if skipped > 0 {
        let reasons: Vec<String> = report
            .skipped
            .iter()
            .map(|(reason, count)| format!("{count} {}", reason.replace('_', " ")))
            .collect();
        text.push_str(&format!(", {skipped} skipped ({})", reasons.join(", ")));
    }
    if report.rejected > 0 {
        text.push_str(&format!(", {} not result lines", report.rejected));
    }
    text.push('.');
    if report.not_sent > 0 {
        text.push_str(&format!(
            " {} lines were not sent: too long, or half-written by a stopped run.",
            report.not_sent
        ));
    }
    for entry in report.entries.iter().take(ENTRIES_SHOWN) {
        let line = entry
            .line
            .map_or_else(|| "A line".to_owned(), |n| format!("Line {n}"));
        let song = entry
            .song_id
            .as_ref()
            .map_or_else(String::new, |id| format!(" ({id})"));
        let message = entry
            .message
            .as_ref()
            .map_or_else(String::new, |m| format!(": {m}"));
        text.push_str(&format!(
            "\n{line}{song}: {} {}{message}",
            entry.status,
            entry.reason.replace('_', " ")
        ));
    }
    let more = report
        .entry_count
        .saturating_sub(ENTRIES_SHOWN.min(report.entries.len()) as u64);
    if more > 0 {
        text.push_str(&format!("\n…and {more} more."));
    }
    text.push_str(if report.dry_run {
        "\nNothing was stored. Upload the results to store them."
    } else {
        "\nThe new values show after the next sync."
    });
    text
}

fn jobs_progress_text(progress: &JobProgress) -> String {
    let mut text = format!("{} of {} jobs", progress.done, progress.total);
    for (count, what) in [
        (progress.failed, "failed"),
        (progress.missing, "missing"),
        (progress.changed, "changed"),
    ] {
        if count > 0 {
            text.push_str(&format!(", {count} {what}"));
        }
    }
    if progress.already > 0 {
        text.push_str(&format!(" ({} were done before)", progress.already));
    }
    if let Some(last) = &progress.last {
        text.push_str(&format!(". Last: {last}"));
    }
    if let Some(error) = &progress.last_error {
        text.push_str(&format!("\nLast error: {error}"));
    }
    text
}

fn jobs_finished_text(progress: &JobProgress) -> String {
    if progress.total == 0 {
        return format!(
            "Job list: all {} jobs are in the result file. Import it on the server.",
            progress.jobs
        );
    }
    let mut text = format!("Job list: {} jobs done", progress.done);
    let mut notes = Vec::new();
    for (count, what) in [
        (progress.failed, "failed"),
        (progress.missing, "not in the music folder"),
        (progress.changed, "changed since the export"),
    ] {
        if count > 0 {
            notes.push(format!("{count} {what}"));
        }
    }
    if !notes.is_empty() {
        text.push_str(&format!(" ({})", notes.join(", ")));
    }
    text.push_str(". Import the result file on the server.");
    text
}

fn progress_text(progress: &Progress) -> String {
    let mut text = format!("{} of {} files", progress.done, progress.total);
    if progress.failed > 0 {
        text.push_str(&format!(", {} failed", progress.failed));
    }
    if let Some(last) = &progress.last {
        text.push_str(&format!(". Last: {last}"));
    }
    if let Some(error) = &progress.last_error {
        text.push_str(&format!("\nLast error: {error}"));
    }
    text
}

fn finished_text(progress: &Progress) -> String {
    match (progress.total, progress.failed) {
        (0, _) => "Analysis: nothing to do.".to_owned(),
        (total, 0) => format!("Analysis: {total} files analysed."),
        (total, failed) => format!(
            "Analysis: {} files analysed, {failed} failed.",
            total - failed
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::*;

    fn pump_until(limit_ms: u64, done: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let end = std::time::Instant::now() + Duration::from_millis(limit_ms);
        while std::time::Instant::now() < end && !done() {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn save(widget: &gtk::Widget, path: &std::path::Path) {
        // Let the window draw first.
        pump_until(400, || false);
        let paintable = gtk::WidgetPaintable::new(Some(widget));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(
            &snapshot,
            f64::from(widget.width()),
            f64::from(widget.height()),
        );
        let Some(node) = snapshot.to_node() else {
            eprintln!("SHOT skipped, nothing drawn: {}", path.display());
            return;
        };
        let renderer = widget
            .native()
            .and_then(|n| n.renderer())
            .expect("renderer");
        renderer
            .render_texture(&node, None)
            .save_to_png(path)
            .expect("png");
        eprintln!("SHOT {}", path.display());
    }

    /// Opens the dialog with a fake folksentia, analyses three files (one
    /// that folksentia cannot read) and saves pictures to `SHOTS`.
    #[test]
    #[ignore = "local: needs a display and SHOTS"]
    fn the_dialog_analyses_the_local_files() {
        let shots = std::path::PathBuf::from(std::env::var("SHOTS").expect("SHOTS"));
        let base = shots.join("analysis");
        let _ = std::fs::remove_dir_all(&base);
        let music = base.join("music");
        std::fs::create_dir_all(&music).expect("music");
        for name in ["a good.flac", "b broken.flac", "c good.flac"] {
            std::fs::write(music.join(name), b"audio").expect("file");
        }
        let program = base.join("folksentia");
        std::fs::write(
            &program,
            r#"#!/bin/sh
for last; do :; done
case "$1" in --version) printf 'folksentia 0.9.0+gui\nChromaprint no\n'; exit 0 ;; esac
/bin/sleep 1
case "$last" in
  *broken*) printf '{"schema":2,"file":"x","error":"no audio decoded"}'; exit 1 ;;
  *) printf '{"schema":2,"file":"x","bpm":118.0,"beats":[0.5,1.0]}' ;;
esac
"#,
        )
        .expect("program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");

        let db = Arc::new(Database::open(base.join("library.db")).expect("db"));
        let now = studio_core::sync::now_ms();
        let folder = studio_core::local_library::add_folder(&db, &music, now).expect("folder");
        studio_core::local_library::scan_folder(&db, &folder, now).expect("scan");
        analysis::set_settings(
            &db,
            &Settings {
                folksentia: Some(program),
                parallel: 1,
            },
        )
        .expect("settings");
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime"),
        );

        gtk::init().expect("gtk");
        let parent = gtk::ApplicationWindow::builder().build();
        parent.present();
        let finished = Rc::new(RefCell::new(String::new()));
        let seen = Rc::clone(&finished);
        let connected: Rc<RefCell<Option<SubsonicClient>>> = Rc::default();
        let current = Rc::clone(&connected);
        let analyses = Analyses::new(
            &runtime,
            Services {
                vault: Arc::new(SecretVault::<SecretService>::session_only("ui check")),
                db: Arc::clone(&db),
            },
            Rc::new(move || current.borrow().clone()),
            Rc::new(move |text| *seen.borrow_mut() = text.to_owned()),
        );
        analyses.present(&parent);
        let dialog = analyses.dialog.borrow().upgrade().expect("dialog");
        pump_until(5000, || dialog.start.is_sensitive());
        assert!(dialog.start.is_sensitive(), "folksentia found");
        assert_eq!(
            dialog.tool.text(),
            format!(
                "folksentia 0.9.0+gui ({})",
                base.join("folksentia")
                    .canonicalize()
                    .expect("path")
                    .display()
            )
        );
        assert_eq!(dialog.summary.text(), "0 of 3 files analysed, 3 to do.");
        save(
            dialog.window.upcast_ref(),
            &shots.join("analysis-1-ready.png"),
        );

        dialog.start.emit_clicked();
        pump_until(1800, || dialog.progress.text().starts_with("1 of 3"));
        assert!(dialog.stop.is_sensitive() && !dialog.start.is_sensitive());
        save(
            dialog.window.upcast_ref(),
            &shots.join("analysis-2-running.png"),
        );

        pump_until(15000, || !finished.borrow().is_empty());
        assert_eq!(*finished.borrow(), "Analysis: 2 files analysed, 1 failed.");
        pump_until(3000, || dialog.summary.text().starts_with("2 of 3"));
        assert_eq!(
            dialog.summary.text(),
            "2 of 3 files analysed, 0 to do, 1 failed."
        );
        save(
            dialog.window.upcast_ref(),
            &shots.join("analysis-3-done.png"),
        );

        // Closing and opening the dialog shows the same state.
        dialog.window.close();
        drop(dialog);
        pump_until(300, || false);
        analyses.present(&parent);
        let dialog = analyses.dialog.borrow().upgrade().expect("dialog");
        pump_until(5000, || dialog.summary.text().starts_with("2 of 3"));
        assert!(!dialog.stop.is_sensitive());

        // A job list from folksonic (#12), run against the same folder.
        let stamp = |name: &str| {
            let meta = std::fs::metadata(music.join(name)).expect("meta");
            let mtime = meta
                .modified()
                .expect("mtime")
                .duration_since(std::time::UNIX_EPOCH)
                .expect("after 1970")
                .as_millis();
            serde_json::json!({"id": format!("so-{name}"), "path": name,
                "size": meta.len(), "mtimeMs": mtime as i64, "features": ["bpm"]})
        };
        let list = serde_json::json!({
            "format": "tinysonic-analysis-jobs", "version": 1,
            "created": "2026-11-13T10:00:00Z", "tool": "folksentia", "schema": 1,
            "options": {"downbeats": true},
            "jobs": [stamp("a good.flac"), stamp("b broken.flac"),
                     {"id": "so-x", "path": "gone.flac", "size": 1, "mtimeMs": 1,
                      "features": ["bpm"]}],
        });
        let jobs_path = base.join("jobs.json");
        std::fs::write(&jobs_path, list.to_string()).expect("jobs");
        {
            let read = jobs::load(&jobs_path).expect("list");
            let mut setup = analyses.setup.borrow_mut();
            setup.list = Some((ListSource::File(jobs_path.clone()), Ok(read)));
            setup.results = Some(base.join("results.jsonl"));
        }
        dialog.show_setup();
        assert_eq!(
            dialog.music.text(),
            music.canonicalize().expect("music").display().to_string(),
            "the local folder is offered"
        );
        assert_eq!(
            dialog.jobs_file.text(),
            "jobs.json: 3 tracks, exported 2026-11-13T10:00:00Z"
        );
        assert!(dialog.run_jobs.is_sensitive());
        finished.borrow_mut().clear();
        dialog.run_jobs.emit_clicked();
        pump_until(15000, || !finished.borrow().is_empty());
        assert_eq!(
            *finished.borrow(),
            "Job list: 3 jobs done (1 failed, 1 not in the music folder). \
             Import the result file on the server."
        );
        let results = std::fs::read_to_string(base.join("results.jsonl")).expect("results");
        assert_eq!(results.lines().count(), 3);
        save(
            dialog.window.upcast_ref(),
            &shots.join("analysis-4-jobs.png"),
        );

        // The same over folksonic's API (#13), with a paired device as the
        // connection, so the key for analysis import is needed.
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        assert!(dialog.server_state.text().starts_with("Not connected"));
        assert!(!dialog.fetch_pending.is_sensitive());
        let mock = runtime.block_on(MockServer::start());
        runtime.block_on(
            Mock::given(method("GET"))
                .and(path("/api/analysis/jobs"))
                .and(query_param("pending", "1"))
                .and(header("X-Api-Key", "tsk_import"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&list))
                .expect(1)
                .mount(&mock),
        );
        for (dry_run, applied) in [(true, 2), (false, 2)] {
            let mut answer = Mock::given(method("POST"))
                .and(path("/api/analysis/results"))
                .and(header("X-Api-Key", "tsk_import"))
                .and(header("Content-Encoding", "gzip"));
            if dry_run {
                answer = answer.and(query_param("dryRun", "1"));
            } else {
                answer = answer.and(wiremock::matchers::query_param_is_missing("dryRun"));
            }
            runtime.block_on(
                answer
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "dryRun": dry_run, "lines": 3, "applied": applied, "changed": 1,
                        "unchanged": 1, "failed": 1, "rejected": 0,
                        "skipped": {"missing": 1},
                        "entries": [{"line": 3, "songId": "so-x", "status": "skipped",
                                     "reason": "missing"}],
                        "changedSongs": [{"songId": "so-a good.flac", "features": ["bpm"]}],
                    })))
                    .expect(1)
                    .mount(&mock),
            );
        }
        let url = studio_core::connection::ServerUrl::parse(
            &mock.uri(),
            studio_core::connection::HttpPolicy::ALLOW_PRIVATE_HTTP,
        )
        .expect("url");
        let http = studio_core::http::client(&studio_core::http::HttpSettings {
            policy: studio_core::connection::HttpPolicy::ALLOW_PRIVATE_HTTP,
            pinned_certificate_pem: None,
        })
        .expect("http");
        let device = studio_core::dpop::DeviceKey::generate().expect("device");
        *connected.borrow_mut() = Some(SubsonicClient::new(
            http,
            url,
            studio_core::subsonic::Auth::Device(device),
        ));
        dialog.refresh();
        pump_until(3000, || dialog.server_state.text().contains("paired"));
        assert!(dialog.server_state.text().contains("as a device"));
        assert!(!dialog.fetch_pending.is_sensitive());
        dialog.key_entry.set_text("tsk_import");
        assert!(dialog.save_key.is_sensitive());
        dialog.save_key.emit_clicked();
        pump_until(3000, || dialog.fetch_pending.is_sensitive());
        assert!(dialog.server_state.text().contains("entered here"));
        assert!(dialog.forget_key.is_sensitive());
        assert_eq!(dialog.key_entry.text(), "");

        dialog.fetch_pending.emit_clicked();
        pump_until(5000, || dialog.jobs_file.text().starts_with("Pending"));
        assert_eq!(
            dialog.jobs_file.text(),
            "Pending jobs from folksonic: 3 tracks, exported 2026-11-13T10:00:00Z"
        );
        assert!(dialog.check_upload.is_sensitive());
        assert!(!dialog.upload.is_sensitive(), "check first");
        finished.borrow_mut().clear();
        dialog.check_upload.emit_clicked();
        pump_until(10000, || !finished.borrow().is_empty());
        assert!(finished.borrow().starts_with("Check: 3 lines in 1 batches"));
        assert!(dialog.upload.is_sensitive());
        save(
            dialog.window.upcast_ref(),
            &shots.join("analysis-5-checked.png"),
        );
        finished.borrow_mut().clear();
        dialog.upload.emit_clicked();
        pump_until(10000, || !finished.borrow().is_empty());
        assert!(
            finished
                .borrow()
                .starts_with("Upload: 3 lines in 1 batches; 2 stored")
        );
        assert!(
            !dialog.upload.is_sensitive(),
            "a new upload needs a new check"
        );
        save(
            dialog.window.upcast_ref(),
            &shots.join("analysis-6-uploaded.png"),
        );
        // Every mock was called exactly once.
        runtime.block_on(mock.verify());
    }

    #[test]
    fn texts_say_how_far_it_is() {
        let status = Status {
            tracks: 10,
            analysed: 6,
            failed: 1,
            pending: 3,
            other_version: 2,
        };
        assert_eq!(
            status_text(&status),
            "6 of 10 files analysed, 3 to do, 1 failed. \
             2 were analysed by another folksentia version."
        );
        assert_eq!(
            status_text(&Status::default()),
            "No local files yet. Add a folder under Music folders."
        );
        let progress = Progress {
            total: 5,
            done: 2,
            failed: 1,
            last: Some("tune.flac".to_owned()),
            last_error: Some("no audio".to_owned()),
        };
        assert_eq!(
            progress_text(&progress),
            "2 of 5 files, 1 failed. Last: tune.flac\nLast error: no audio"
        );
        assert_eq!(
            finished_text(&Progress {
                done: 5,
                ..progress
            }),
            "Analysis: 4 files analysed, 1 failed."
        );

        let jobs = JobProgress {
            jobs: 10,
            already: 4,
            total: 6,
            done: 3,
            failed: 1,
            missing: 1,
            changed: 0,
            last: Some("A/tune.flac".to_owned()),
            last_error: None,
        };
        assert_eq!(
            jobs_progress_text(&jobs),
            "3 of 6 jobs, 1 failed, 1 missing (4 were done before). Last: A/tune.flac"
        );
        assert_eq!(
            jobs_finished_text(&jobs),
            "Job list: 3 jobs done (1 failed, 1 not in the music folder). \
             Import the result file on the server."
        );
        assert_eq!(
            jobs_finished_text(&JobProgress { total: 0, ..jobs }),
            "Job list: all 10 jobs are in the result file. Import it on the server."
        );
        let mut report = ImportReport {
            dry_run: true,
            batches: 2,
            lines: 10,
            applied: 7,
            changed: 3,
            unchanged: 4,
            failed: 1,
            rejected: 1,
            changed_songs: 3,
            not_sent: 1,
            entry_count: 8,
            ..ImportReport::default()
        };
        report.skipped.insert("stale".to_owned(), 1);
        report.skipped.insert("missing".to_owned(), 1);
        report.entries = (1..=7)
            .map(|n| server_api::ImportEntry {
                line: (n != 2).then_some(n),
                song_id: (n == 1).then(|| "so-1".to_owned()),
                status: "skipped".to_owned(),
                reason: "tool_error".to_owned(),
                message: (n == 1).then(|| "no audio".to_owned()),
            })
            .collect();
        let text = report_text(&report);
        assert!(text.starts_with(
            "Check: 10 lines in 2 batches; 7 would be stored (3 change a value, 1 failed runs), \
             2 skipped (1 missing, 1 stale), 1 not result lines. 1 lines were not sent"
        ));
        assert!(text.contains("\nLine 1 (so-1): skipped tool error: no audio\nA line: skipped"));
        assert!(text.contains("\n…and 3 more.\nNothing was stored."));
        report.dry_run = false;
        assert!(report_text(&report).ends_with("The new values show after the next sync."));
        assert!(report_text(&report).contains("7 stored"));

        let help = import_text(Some(std::ffi::OsStr::new("out.jsonl")), true);
        assert!(help.contains(
            "tinysonic analysis import -c /etc/tinysonic/tinysonic.toml -dry-run -size-only out.jsonl"
        ));
        assert!(help.contains("tinysonic.toml -size-only out.jsonl\n"));
    }
}
