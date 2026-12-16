use crate::overlay::ReviewPrompt;

use super::*;

pub(super) struct Pending {
    pub prompt: ReviewPrompt,
    pub update: Update,
    tool_id: Option<String>,
    withdrawn: bool,
}

impl Pending {
    pub(super) fn withdraw(&mut self, id: Option<&str>) {
        // A model may withdraw its own proposal. The prompt belongs to the user.
        if let Some(tool) = &self.tool_id
            && id.is_none_or(|id| id == tool)
        {
            self.withdrawn = true;
        }
    }
}

impl Owner {
    pub(super) fn propose(
        &mut self,
        update: Update,
        mut reply: Destination,
        review_id: u64,
        deadline: Instant,
    ) {
        self.status.state = Reviewing;
        self.status.review_id = Some(review_id);
        self.pending = Some(Pending {
            prompt: ReviewPrompt {
                review_id,
                deadline,
                summary: gate::summary(&update),
            },
            update,
            tool_id: reply.command_id.take(),
            withdrawn: false,
        });
        let mut scene = self.scene();
        let mut work = self.work();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.desktop.release_all_inputs()).await?;
                scene.bounds = work.before().await?.bounds;
                work.wait(work.overlay.present(scene)).await
            }
            .await;
            (work, Completion::Proposed(reply, result))
        }));
    }

    pub(super) async fn cancel_review(&mut self, id: u64) -> Result<(), ControlError> {
        if self.status.review_id != Some(id) {
            return Err(ControlError::InvalidRequest("No matching review".into()));
        }
        self.interrupt(Paused).await
    }

    async fn refuse_withdrawn(&mut self, reply: Destination) {
        let _ = self.interrupt(Paused).await;
        self.respond(
            reply,
            Ok(ResultMsg::Failed(
                "Tool call cancelled before confirmation".into(),
            )),
        );
    }

    pub(super) async fn confirm_review(&mut self, id: u64, reply: Destination) {
        if self.status.review_id != Some(id) || self.job.is_some() {
            self.respond(
                reply,
                Err(ControlError::InvalidRequest("No matching review".into())),
            );
            return;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.withdrawn)
        {
            self.refuse_withdrawn(reply).await;
            return;
        }
        let mut work = self.work();
        let mut scene = self.scene();
        scene.pill = PillState::Running;
        self.job = Some(Box::pin(async move {
            let result = async {
                let before = work.last.clone().expect("review has a baseline");
                let after = work.capture(work.capture_request.clone()).await?;
                let gate = gate::recheck(&before, &after);
                if gate == Gate::Allow {
                    work.wait(work.overlay.present(scene)).await?;
                }
                Ok(gate)
            }
            .await;
            (work, Completion::Rechecked(reply, result))
        }));
    }

    pub(super) async fn rechecked(
        &mut self,
        mut reply: Destination,
        result: Result<Gate, ControlError>,
    ) {
        let pending = self
            .pending
            .take()
            .expect("recheck belongs to active review");
        // A withdrawal can also arrive during the asynchronous screen capture.
        if pending.withdrawn {
            self.refuse_withdrawn(reply).await;
            return;
        }
        reply.command_id = pending.tool_id;
        self.status.review_id = None;
        let result = match result {
            Ok(Gate::Allow) if Instant::now() < pending.prompt.deadline => {
                self.status.state = Running;
                self.execute(pending.update, reply);
                return;
            }
            Ok(Gate::Block(reason)) => Ok(ResultMsg::Failed(reason)),
            Ok(_) => Ok(ResultMsg::Failed("Review expired".into())),
            Err(err) => Err(err),
        };
        let _ = self.interrupt(Paused).await;
        self.respond(reply, result);
    }
}
