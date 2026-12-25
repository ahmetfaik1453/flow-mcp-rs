use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};

use crate::chrome::{create_flow_tab, PAGE_SCOPE};
use crate::util::{iso_now, short_id};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRef {
    pub image: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneParams {
    pub prompt: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub max_credits: i64,
    pub duration: Option<u32>,
    pub resolution: Option<String>,
    pub model: Option<String>,
    pub aspect_ratio: Option<String>,
    pub variants: Option<u32>,
    pub first_frame: Option<String>,
    pub last_frame: Option<String>,
    pub reference_images: Option<Vec<String>>,
    pub chain_from: Option<String>,
    pub reference_from: Option<String>,
    pub edit_asset: Option<String>,
    pub agent_scenes: Option<Vec<String>>,
    pub agent_numbers: Option<Vec<usize>>,
    pub agent_refs: Option<Vec<AgentRef>>,
    pub agent_scene_refs: Option<Vec<Vec<String>>>,
    pub agent_ref_assets: Option<Vec<String>>,
    pub continue_from: Option<String>,
    pub attach: Option<Vec<String>>,
    pub continue_mode: Option<String>,
    pub retries: Option<u32>,
    pub download_quality: Option<String>,
    pub output_dir: String,
    pub file_stem: String,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub status: JobStatus,
    pub params: SceneParams,
    pub files: Vec<String>,
    pub attempts: u32,
    pub credits: Option<i64>,
    pub progress: Option<String>,
    pub note: Option<String>,
    pub error: Option<String>,
    pub failed_scenes: Option<Vec<usize>>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: String,
    pub status: JobStatus,
    pub project: String,
    pub scene: String,
    pub prompt: String,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_scenes: Option<Vec<usize>>,
}

impl Job {
    pub fn view(&self) -> JobView {
        JobView {
            id: self.id.clone(),
            status: self.status,
            project: self.params.output_dir.clone(),
            scene: self.params.file_stem.clone(),
            prompt: self.params.prompt.clone(),
            attempts: self.attempts,
            credits: self.credits,
            progress: self.progress.clone(),
            files: self.files.clone(),
            note: self.note.clone(),
            error: self.error.clone(),
            failed_scenes: self.failed_scenes.clone(),
        }
    }
}

pub type JobRunner = Arc<
    dyn Fn(Arc<Mutex<Job>>) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>
        + Send
        + Sync,
>;

struct QueueInner {
    order: Vec<String>,
    jobs: HashMap<String, Arc<Mutex<Job>>>,
    active_workers: usize,
    paused_reason: Option<String>,
}

/// High-performance concurrent job queue with event-driven wait notifications.
#[derive(Clone)]
pub struct JobQueue {
    inner: Arc<Mutex<QueueInner>>,
    runner: JobRunner,
    max_concurrency: usize,
    notify: Arc<Notify>,
    use_tabs: bool,
}

impl JobQueue {
    pub fn new(runner: JobRunner) -> Self {
        let max_concurrency = env::var("FLOW_MCP_CONCURRENCY")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 10);
        Self {
            inner: Arc::new(Mutex::new(QueueInner {
                order: Vec::new(),
                jobs: HashMap::new(),
                active_workers: 0,
                paused_reason: None,
            })),
            runner,
            max_concurrency,
            notify: Arc::new(Notify::new()),
            use_tabs: true,
        }
    }

    #[cfg(test)]
    pub fn new_without_tabs(runner: JobRunner, max_concurrency: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(QueueInner {
                order: Vec::new(),
                jobs: HashMap::new(),
                active_workers: 0,
                paused_reason: None,
            })),
            runner,
            max_concurrency: max_concurrency.clamp(1, 10),
            notify: Arc::new(Notify::new()),
            use_tabs: false,
        }
    }

    pub async fn add(&self, params: SceneParams) -> JobView {
        let id = short_id();
        let job = Job {
            id: id.clone(),
            status: JobStatus::Queued,
            params,
            files: Vec::new(),
            attempts: 0,
            credits: None,
            progress: None,
            note: None,
            error: None,
            failed_scenes: None,
            created_at: iso_now(),
            finished_at: None,
        };
        let view = job.view();
        {
            let mut inner = self.inner.lock().await;
            inner.order.push(id.clone());
            inner.jobs.insert(id, Arc::new(Mutex::new(job)));
        }
        self.kick().await;
        view
    }

    pub async fn busy(&self) -> bool {
        let inner = self.inner.lock().await;
        inner.active_workers > 0
    }

    pub async fn paused_reason(&self) -> Option<String> {
        self.inner.lock().await.paused_reason.clone()
    }

    pub async fn get_arc(&self, id: &str) -> Option<Arc<Mutex<Job>>> {
        self.inner.lock().await.jobs.get(id).cloned()
    }

    pub async fn get_view(&self, id: &str) -> Option<JobView> {
        let arc = self.get_arc(id).await?;
        let j = arc.lock().await;
        Some(j.view())
    }

    pub async fn list_views(&self) -> Vec<JobView> {
        let arcs: Vec<Arc<Mutex<Job>>> = {
            let inner = self.inner.lock().await;
            inner
                .order
                .iter()
                .filter_map(|id| inner.jobs.get(id).cloned())
                .collect()
        };
        let mut out = Vec::with_capacity(arcs.len());
        for arc in arcs {
            out.push(arc.lock().await.view());
        }
        out
    }

    pub async fn cancel(&self, id: &str) -> Option<JobView> {
        let arc = self.get_arc(id).await?;
        let view = {
            let mut j = arc.lock().await;
            if j.status == JobStatus::Queued {
                j.status = JobStatus::Cancelled;
                j.finished_at = Some(iso_now());
            }
            j.view()
        };
        self.notify.notify_waiters();
        Some(view)
    }

    pub async fn retry(&self, id: &str) -> Option<JobView> {
        let arc = self.get_arc(id).await?;
        let requeued = {
            let mut j = arc.lock().await;
            if j.status == JobStatus::Failed || j.status == JobStatus::Cancelled {
                j.status = JobStatus::Queued;
                j.error = None;
                j.finished_at = None;
                true
            } else {
                false
            }
        };
        if requeued {
            self.kick().await;
        }
        let j = arc.lock().await;
        Some(j.view())
    }

    /// Self-healing recovery: requeues any stuck Running jobs and clears paused_reason.
    pub async fn reset_stuck_jobs(&self) -> usize {
        let arcs: Vec<Arc<Mutex<Job>>> = {
            let mut inner = self.inner.lock().await;
            inner.paused_reason = None;
            inner.active_workers = 0;
            inner.jobs.values().cloned().collect()
        };
        let mut reset = 0usize;
        for arc in arcs {
            let mut j = arc.lock().await;
            if j.status == JobStatus::Running {
                j.status = JobStatus::Queued;
                j.error = None;
                reset += 1;
            }
        }
        self.notify.notify_waiters();
        if reset > 0 {
            self.kick().await;
        }
        reset
    }

    pub fn notify_handle(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    pub fn kick(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
        loop {
            let next_job = {
                let mut inner = self.inner.lock().await;
                if inner.active_workers >= self.max_concurrency {
                    return;
                }
                let mut picked: Option<Arc<Mutex<Job>>> = None;
                for id in &inner.order {
                    if let Some(arc) = inner.jobs.get(id) {
                        if let Ok(mut j) = arc.try_lock() {
                            if j.status == JobStatus::Queued {
                                j.status = JobStatus::Running;
                                j.attempts += 1;
                                picked = Some(arc.clone());
                                break;
                            }
                        }
                    }
                }
                if let Some(arc) = picked {
                    inner.active_workers += 1;
                    Some(arc)
                } else {
                    None
                }
            };

            let job_arc = match next_job {
                Some(j) => j,
                None => return,
            };

            let q = self.clone();
            tokio::spawn(async move {
                let res = if q.use_tabs {
                    match create_flow_tab().await {
                        Ok(tab) => {
                            let tab_close = tab.clone();
                            let r = PAGE_SCOPE.scope(tab, (q.runner)(job_arc.clone())).await;
                            tab_close.close().await;
                            r
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    (q.runner)(job_arc.clone()).await
                };

                {
                    let mut j = job_arc.lock().await;
                    match res {
                        Ok(files) => {
                            j.files = files;
                            j.status = JobStatus::Done;
                            j.error = None;
                        }
                        Err(err) => {
                            let retryable = err
                                .to_ascii_lowercase()
                                .contains("agent finished without creating");
                            let max_r = j.params.retries.unwrap_or(1);
                            j.error = Some(err);
                            j.status = if retryable && j.attempts <= max_r {
                                JobStatus::Queued
                            } else {
                                JobStatus::Failed
                            };
                        }
                    }
                    j.finished_at = Some(iso_now());
                }

                {
                    let mut inner = q.inner.lock().await;
                    inner.active_workers = inner.active_workers.saturating_sub(1);
                }
                q.notify.notify_waiters();
                // Trigger next queued job
                q.kick().await;
            });
        }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{sleep, Duration};

    fn dummy_params(prompt: &str) -> SceneParams {
        SceneParams {
            prompt: prompt.into(),
            kind: "image".into(),
            max_credits: 0,
            duration: None,
            resolution: None,
            model: None,
            aspect_ratio: None,
            variants: None,
            first_frame: None,
            last_frame: None,
            reference_images: None,
            chain_from: None,
            reference_from: None,
            edit_asset: None,
            agent_scenes: None,
            agent_numbers: None,
            agent_refs: None,
            agent_scene_refs: None,
            agent_ref_assets: None,
            continue_from: None,
            attach: None,
            continue_mode: None,
            retries: Some(1),
            download_quality: None,
            output_dir: "/tmp/out".into(),
            file_stem: "scene-01".into(),
        }
    }

    #[tokio::test]
    async fn test_queue_concurrency_and_cancel() {
        let runner: JobRunner = Arc::new(|job| {
            Box::pin(async move {
                let prompt = job.lock().await.params.prompt.clone();
                sleep(Duration::from_millis(40)).await;
                if prompt == "fail" {
                    Err("boom".into())
                } else {
                    Ok(vec![format!("/tmp/{}.png", prompt)])
                }
            })
        });
        let q = JobQueue::new_without_tabs(runner, 1);
        let j1 = q.add(dummy_params("ok1")).await;
        let j2 = q.add(dummy_params("cancel_me")).await;
        let j3 = q.add(dummy_params("fail")).await;

        let cancelled = q.cancel(&j2.id).await.unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);

        for _ in 0..40 {
            let list = q.list_views().await;
            if list.iter().all(|j| j.status != JobStatus::Queued && j.status != JobStatus::Running) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(q.get_view(&j1.id).await.unwrap().status, JobStatus::Done);
        assert_eq!(q.get_view(&j2.id).await.unwrap().status, JobStatus::Cancelled);
        assert_eq!(q.get_view(&j3.id).await.unwrap().status, JobStatus::Failed);
    }
}
