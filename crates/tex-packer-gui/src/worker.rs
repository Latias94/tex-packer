use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use tex_packer_pipeline::{
    AdvisorReport, BuildReport, BuildRequest, DecodedAssetSet, ProjectManifest,
    advise_decoded_assets, execute_build,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Preview,
    Export,
}

pub struct JobOutcome {
    pub revision: u64,
    pub kind: JobKind,
    pub result: Result<BuildReport, String>,
    pub advisor: Option<AdvisorReport>,
}

/// Manages background packing/export workers with monotonic revision gating,
/// cooperative `AtomicBool` cancellation, and explicit `egui::Context::request_repaint()`.
pub struct JobManager {
    tx: Sender<JobOutcome>,
    rx: Receiver<JobOutcome>,
    latest_revision: u64,
    in_flight: Option<(u64, JobKind, Arc<AtomicBool>)>,
}

impl Default for JobManager {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            latest_revision: 0,
            in_flight: None,
        }
    }
}

impl JobManager {
    pub fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn busy_kind(&self) -> Option<JobKind> {
        self.in_flight.as_ref().map(|(_, k, _)| *k)
    }

    /// Cancels any currently running job and invalidates pending results.
    pub fn cancel_all(&mut self) {
        self.latest_revision = self.latest_revision.wrapping_add(1);
        if let Some((_, _, flag)) = self.in_flight.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Launches a background preview or export build.
    ///
    /// Cancels any older in-flight job immediately, shares `preloaded_assets` via `Arc` without
    /// pixel cloning, and wakes the UI via `ctx.request_repaint()` upon completion.
    pub fn spawn(
        &mut self,
        ctx: &egui::Context,
        kind: JobKind,
        manifest: ProjectManifest,
        base_dir: PathBuf,
        preloaded_assets: Option<Arc<DecodedAssetSet>>,
        compute_advisor: bool,
    ) {
        self.cancel_all();
        let revision = self.latest_revision;
        let cancel = Arc::new(AtomicBool::new(false));
        self.in_flight = Some((revision, kind, Arc::clone(&cancel)));

        let tx = self.tx.clone();
        let repaint_ctx = ctx.clone();

        std::thread::spawn(move || {
            let dry_run = matches!(kind, JobKind::Preview);
            let res = execute_build(BuildRequest {
                manifest: &manifest,
                base_dir: &base_dir,
                dry_run,
                cancel: Some(&cancel),
                preloaded_assets,
                retain_rendered_pages: true,
            })
            .map_err(|e| e.to_string());

            let advisor = if compute_advisor && let Ok(ref report) = res {
                Some(advise_decoded_assets(&report.assets, &manifest, &base_dir))
            } else {
                None
            };

            let _ = tx.send(JobOutcome {
                revision,
                kind,
                result: res,
                advisor,
            });
            repaint_ctx.request_repaint();
        });
    }

    /// Drains finished worker messages, discarding stale revisions automatically.
    pub fn poll(&mut self) -> Option<JobOutcome> {
        let mut latest_valid = None;
        while let Ok(outcome) = self.rx.try_recv() {
            if outcome.revision == self.latest_revision {
                if let Some((rev, _, _)) = &self.in_flight
                    && *rev == outcome.revision
                {
                    self.in_flight = None;
                }
                latest_valid = Some(outcome);
            }
        }
        latest_valid
    }
}
