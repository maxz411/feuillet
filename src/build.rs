//! Builds the scenes of pages away from the thread that draws, where there are threads.

use vello::Scene;

use crate::Document;

/// A page and the pixels per point to draw it for.
pub(crate) type Job = (usize, f64);

/// Builds one page's scene at a time on a thread of its own, which ends with the builder.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Builder {
    jobs: std::sync::mpsc::Sender<Job>,
    scenes: std::sync::mpsc::Receiver<(Job, Scene)>,
    busy: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Builder {
    pub(crate) fn new(mut document: Document) -> Self {
        let (jobs, todo) = std::sync::mpsc::channel::<Job>();
        let (done, scenes) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for job in todo {
                if done.send((job, document.page_scene(job.0, job.1))).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs,
            scenes,
            busy: false,
        }
    }

    /// Hands over a scene that has been built since the last call, and when nothing is being
    /// built, starts on the first of the `wanted` jobs.
    pub(crate) fn build(&mut self, wanted: &[Job]) -> Option<(Job, Scene)> {
        let built = self.scenes.try_recv().ok();
        self.busy &= built.is_none();
        let done = built.as_ref().map(|(job, _)| *job);
        if !self.busy
            && let Some(job) = wanted.iter().find(|job| Some(**job) != done)
        {
            self.busy = self.jobs.send(*job).is_ok();
        }
        built
    }
}

/// Without threads, builds the scene when it is asked for.
#[cfg(target_arch = "wasm32")]
pub(crate) struct Builder {
    document: Document,
}

#[cfg(target_arch = "wasm32")]
impl Builder {
    pub(crate) fn new(document: Document) -> Self {
        Self { document }
    }

    /// Builds the first of the `wanted` jobs.
    pub(crate) fn build(&mut self, wanted: &[Job]) -> Option<(Job, Scene)> {
        let job = *wanted.first()?;
        Some((job, self.document.page_scene(job.0, job.1)))
    }
}
