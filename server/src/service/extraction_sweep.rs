use std::collections::{HashSet, VecDeque};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{domain::PromptMemoryExtractJob, storage::PromptRunPoolRef};

type Cursor = Option<(DateTime<Utc>, Uuid)>;

/// Owned by one worker invocation. No shared mutable cache or lock spans an await;
/// database claims remain the authority when workers encounter the same window.
pub(super) struct ExtractSweep {
    pub projects: std::vec::IntoIter<String>,
    pub current: Option<ProjectSweep>,
}

impl ExtractSweep {
    pub fn new(projects: Vec<String>) -> Self {
        Self {
            projects: projects.into_iter(),
            current: None,
        }
    }

    pub fn remaining_projects(&self) -> usize {
        self.projects.len() + usize::from(self.current.as_ref().is_some_and(|p| !p.finished))
    }

    pub fn complete(&mut self, job: &PromptMemoryExtractJob, consumed: &[Uuid], terminal: bool) {
        let Some(project) = self.current.as_mut() else {
            return;
        };
        debug_assert_eq!(project.project, job.project);
        if terminal {
            project
                .terminal_fingerprints
                .insert(job.pool_fingerprint.clone());
        }
        // Only windows overlapping consumed evidence can have changed. Revisit that
        // bounded neighborhood, never the unchanged prefix of the project. This also
        // regroups unselected evidence after a successful extraction at the tail.
        if let Some(index) = project
            .history
            .iter()
            .position(|window| window.run_ids.iter().any(|id| consumed.contains(id)))
        {
            project.after = project.history[index].after;
            project.finished = false;
            project.history.truncate(index);
        }
    }
}

pub(super) struct ProjectSweep {
    pub project: String,
    pub terminal_fingerprints: HashSet<String>,
    pub after: Cursor,
    pub finished: bool,
    history: VecDeque<Window>,
}

struct Window {
    after: Cursor,
    end: (DateTime<Utc>, Uuid),
    run_ids: Vec<Uuid>,
}

impl ProjectSweep {
    pub fn new(project: String, terminal_fingerprints: HashSet<String>) -> Self {
        Self {
            project,
            terminal_fingerprints,
            after: None,
            finished: false,
            history: VecDeque::new(),
        }
    }

    pub fn advance(&mut self, refs: &[PromptRunPoolRef], step: usize, has_more: bool) {
        // With half-window overlap, at most two windows can overlap the next one.
        // Discard history only when starting the next scan, after completion had a
        // chance to invalidate an overlapping previous window.
        while self
            .history
            .front()
            .is_some_and(|window| Some(window.end) <= self.after)
        {
            self.history.pop_front();
        }
        let last = refs.last().expect("nonempty extraction window");
        self.history.push_back(Window {
            after: self.after,
            end: (last.created_at, last.id),
            run_ids: refs.iter().map(|r| r.id).collect(),
        });
        self.finished = !has_more;
        if has_more {
            let last_in_step = &refs[step - 1];
            self.after = Some((last_in_step.created_at, last_in_step.id));
        }
    }
}
