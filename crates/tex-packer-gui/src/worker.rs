use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

use tex_packer_pipeline::{
    AdvisorReport, BuildReport, BuildRequest, DecodedAssetSet, PipelineError, ProjectManifest,
    advise_decoded_assets, execute_build,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Preview,
    Export,
}

/// Typed outcome of a background preview or export job (never relies on error prose matching).
pub enum JobStatus {
    Completed(Box<BuildReport>),
    Cancelled,
    Failed(String),
}

pub struct JobOutcome {
    pub revision: u64,
    pub kind: JobKind,
    pub status: JobStatus,
    pub advisor: Option<AdvisorReport>,
}

struct WorkerRequest {
    revision: u64,
    kind: JobKind,
    manifest: ProjectManifest,
    base_dir: PathBuf,
    preloaded_assets: Option<Arc<DecodedAssetSet>>,
    compute_advisor: bool,
    cancel: Arc<AtomicBool>,
    repaint_ctx: egui::Context,
}

/// Manages one owned, persistent background packing/export worker thread with monotonic
/// revision gating, queued-request coalescing, cooperative `AtomicBool` cancellation,
/// panic isolation, explicit `egui::Context::request_repaint()`, and graceful `Drop` join.
pub struct JobManager {
    req_tx: Option<Sender<WorkerRequest>>,
    res_rx: Receiver<JobOutcome>,
    res_tx: Sender<JobOutcome>,
    worker: Option<JoinHandle<()>>,
    latest_revision: u64,
    in_flight: Option<(u64, JobKind, Arc<AtomicBool>)>,
}

impl Default for JobManager {
    fn default() -> Self {
        let (res_tx, res_rx) = mpsc::channel();
        Self {
            req_tx: None,
            res_rx,
            res_tx,
            worker: None,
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

    fn ensure_worker(&mut self) -> std::io::Result<&Sender<WorkerRequest>> {
        if self.req_tx.is_none() {
            let (req_tx, req_rx) = mpsc::channel::<WorkerRequest>();
            let res_tx = self.res_tx.clone();
            let handle = std::thread::Builder::new()
                .name("tex-packer-gui-worker".into())
                .spawn(move || worker_loop(req_rx, res_tx))?;
            self.req_tx = Some(req_tx);
            self.worker = Some(handle);
        }
        Ok(self
            .req_tx
            .as_ref()
            .expect("worker request channel initialized"))
    }

    /// Submits a background preview or export build to the owned worker thread.
    ///
    /// Never cancels an active [`JobKind::Export`] when a [`JobKind::Preview`] is requested
    /// (returns `false` so the caller can defer the preview until the export finishes).
    /// Returns `true` when the job was accepted.
    pub fn spawn(
        &mut self,
        ctx: &egui::Context,
        kind: JobKind,
        manifest: ProjectManifest,
        base_dir: PathBuf,
        preloaded_assets: Option<Arc<DecodedAssetSet>>,
        compute_advisor: bool,
    ) -> bool {
        if kind == JobKind::Preview && self.busy_kind() == Some(JobKind::Export) {
            return false;
        }
        self.cancel_all();
        let revision = self.latest_revision;
        let cancel = Arc::new(AtomicBool::new(false));
        self.in_flight = Some((revision, kind, Arc::clone(&cancel)));

        let req = WorkerRequest {
            revision,
            kind,
            manifest,
            base_dir,
            preloaded_assets,
            compute_advisor,
            cancel,
            repaint_ctx: ctx.clone(),
        };
        let tx = match self.ensure_worker() {
            Ok(tx) => tx,
            Err(err) => {
                self.in_flight = None;
                let _ = self.res_tx.send(JobOutcome {
                    revision,
                    kind,
                    status: JobStatus::Failed(format!("failed to spawn background worker: {err}")),
                    advisor: None,
                });
                ctx.request_repaint();
                return true;
            }
        };
        if tx.send(req).is_err() {
            // Worker terminated unexpectedly; drop stale handles and surface typed failure.
            self.req_tx = None;
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
            self.in_flight = None;
            let _ = self.res_tx.send(JobOutcome {
                revision,
                kind,
                status: JobStatus::Failed("background worker exited unexpectedly".into()),
                advisor: None,
            });
            ctx.request_repaint();
        }
        true
    }

    /// Drains finished worker messages, discarding stale revisions automatically.
    pub fn poll(&mut self) -> Option<JobOutcome> {
        let mut latest_valid = None;
        while let Ok(outcome) = self.res_rx.try_recv() {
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

impl Drop for JobManager {
    fn drop(&mut self) {
        self.cancel_all();
        self.req_tx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(req_rx: Receiver<WorkerRequest>, res_tx: Sender<JobOutcome>) {
    while let Ok(mut req) = req_rx.recv() {
        // Coalesce bursty queued Preview repacks ONLY — never drop an explicit Export request!
        if req.kind == JobKind::Preview {
            while let Ok(newer) = req_rx.try_recv() {
                req = newer;
                if req.kind == JobKind::Export {
                    break;
                }
            }
        }

        let WorkerRequest {
            revision,
            kind,
            manifest,
            base_dir,
            preloaded_assets,
            compute_advisor,
            cancel,
            repaint_ctx,
        } = req;

        if cancel.load(Ordering::Relaxed) {
            let _ = res_tx.send(JobOutcome {
                revision,
                kind,
                status: JobStatus::Cancelled,
                advisor: None,
            });
            repaint_ctx.request_repaint();
            continue;
        }

        let dry_run = matches!(kind, JobKind::Preview);
        let run_result = catch_unwind(AssertUnwindSafe(move || {
            let build = execute_build(BuildRequest {
                manifest: &manifest,
                base_dir: &base_dir,
                dry_run,
                cancel: Some(&cancel),
                preloaded_assets,
                retain_rendered_pages: dry_run,
            });
            match build {
                Ok(report) => {
                    let advisor = compute_advisor
                        .then(|| advise_decoded_assets(&report.assets, &manifest, &base_dir));
                    (JobStatus::Completed(Box::new(report)), advisor)
                }
                Err(PipelineError::Cancelled) => (JobStatus::Cancelled, None),
                Err(err) => (JobStatus::Failed(err.to_string()), None),
            }
        }));

        let (status, advisor) = match run_result {
            Ok(pair) => pair,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic payload".into());
                (
                    JobStatus::Failed(format!("internal worker panic: {msg}")),
                    None,
                )
            }
        };

        let _ = res_tx.send(JobOutcome {
            revision,
            kind,
            status,
            advisor,
        });
        repaint_ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_manager_lazy_worker_typed_failure_and_clean_drop() {
        let mut mgr = JobManager::default();
        assert!(!mgr.is_busy());
        assert!(mgr.worker.is_none());

        let ctx = egui::Context::default();
        let bad_manifest = ProjectManifest::ad_hoc(
            PathBuf::from("__nonexistent_tex_packer_gui_test_dir__"),
            PathBuf::from("out"),
        );
        let accepted = mgr.spawn(
            &ctx,
            JobKind::Preview,
            bad_manifest.clone(),
            PathBuf::from("."),
            None,
            false,
        );
        assert!(accepted);
        assert!(mgr.is_busy());
        assert!(mgr.worker.is_some());

        // Wait deterministically on the result channel (zero busy-wait/sleep).
        let outcome = mgr
            .res_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker did not produce outcome within 5s");
        if let Some((rev, _, _)) = &mgr.in_flight
            && *rev == outcome.revision
        {
            mgr.in_flight = None;
        }
        assert!(!mgr.is_busy());
        assert!(matches!(outcome.status, JobStatus::Failed(_)));

        // Active Export must NOT be cancelled or preempted by an auto-Preview request.
        assert!(mgr.spawn(
            &ctx,
            JobKind::Export,
            bad_manifest.clone(),
            PathBuf::from("."),
            None,
            false,
        ));
        assert!(!mgr.spawn(
            &ctx,
            JobKind::Preview,
            bad_manifest,
            PathBuf::from("."),
            None,
            false,
        ));
        assert_eq!(mgr.busy_kind(), Some(JobKind::Export));

        // Drop cleanly cancels, closes channel, and joins worker thread without hanging.
        drop(mgr);
    }
}
