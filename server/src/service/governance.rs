use super::MemoryService;
use crate::domain::{
    governance::{CurateMemory, MergeTopics, TopicMergeResult},
    PromptMemory,
};
use anyhow::Result;
use uuid::Uuid;

impl MemoryService {
    pub(crate) async fn curate_prompt_memory(
        &self,
        id: Uuid,
        patch: CurateMemory,
    ) -> Result<PromptMemory> {
        self.timeline_store
            .curate_prompt_memory(id, &patch.validate(id)?)
            .await
    }

    pub(crate) async fn merge_topics(&self, request: MergeTopics) -> Result<TopicMergeResult> {
        self.timeline_store.merge_topics(&request.validate()?).await
    }
}
