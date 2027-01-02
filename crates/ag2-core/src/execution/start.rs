//! Reconcile the requested entry point before handing control to the model loop.
use super::*;

impl<D: Send + 'static> Turn<'_, D> {
    pub(super) async fn begin(
        &self,
        start: Start,
        scope: &Scope,
        budget: &Budget,
        errors: &mut Vec<Error>,
    ) -> Result<(Vec<Event>, ActivePlugins), Error> {
        let cfg = &self.config;
        let mut events = self.history().await?;
        let mut start = start;
        let mut inbox = crate::background::Inbox::default();
        if let Start::Ask(prompt) = &mut start
            && !prompt.0.is_empty()
        {
            inbox = self.background_inbox(&events).await?;
            inbox.prepend(prompt);
        }
        let mut plugins =
            ActivePlugins::open(cfg, self.id(), scope, &self.context, &start, &events).await?;
        match start {
            Start::Ask(text) => {
                if text.0.is_empty() {
                    return Err(Error::Config("a prompt needs at least one input".into()));
                }
                if let Some(Event::PendingApproval { id, calls }) = events.last() {
                    return Err(self.pending(id, calls));
                }
                if !events.is_empty() {
                    let replay = Replay::try_from(events)?;
                    if let ReplayPoint::Tools { pending, .. } = replay.point() {
                        return Err(Error::Unresolved(pending[0].id.clone()));
                    }
                    if matches!(replay.point(), ReplayPoint::Model | ReplayPoint::FinalTool)
                        && !matches!(
                            crate::replay::trigger(replay.events()),
                            Some(Event::ModelRequest(_))
                        )
                    {
                        return Err(Error::Config(
                            "recover the interrupted tool round before asking".into(),
                        ));
                    }
                    events = replay.into_events();
                }
                self.record(&mut events, vec![inbox.mark(plugins.input(text))])
                    .await?;
            }
            start @ (Start::Resume(_) | Start::Recover) => {
                let importing = matches!(start, Start::Resume(_));
                if importing && matches!(events.last(), Some(Event::PendingApproval { .. })) {
                    return Err(Error::Config(
                        "resolve the existing approval before replacing history".into(),
                    ));
                }
                let source = if let Start::Resume(trajectory) = start {
                    trajectory
                } else {
                    events.clone()
                };
                let replay = Replay::try_from(source)?;
                let pending_round = match replay.point() {
                    ReplayPoint::Finished => {
                        return Err(Error::Config("no interrupted turn".into()));
                    }
                    ReplayPoint::PendingApproval { id, calls } => {
                        if importing {
                            return Err(Error::Config(
                                "approval belongs to its original conversation".into(),
                            ));
                        }
                        return Err(self.pending(id, calls));
                    }
                    ReplayPoint::Tools { pending, .. } => {
                        // An older copy must not overwrite progress journalled
                        // since import. Reopen this conversation and recover it.
                        if importing && !events.is_empty() {
                            return Err(Error::Config(
                                "import incomplete tools into a fresh conversation or use recover"
                                    .into(),
                            ));
                        }
                        let round = plugins.round(cfg, scope, replay.events()).await?;
                        round.verify(replay.events(), pending)?;
                        for call in pending {
                            if !cfg.is_client_tool(&call.name) && !self.can_retry(call, &round) {
                                return Err(Error::Unresolved(call.id.clone()));
                            }
                        }
                        Some(round)
                    }
                    ReplayPoint::Model | ReplayPoint::FinalTool => None,
                };
                if replay.events() != events {
                    cfg.history.replace(self.id(), replay.events()).await?;
                }
                if let Some(round) = pending_round {
                    let (verified, batch) = replay.into_batch()?;
                    events = verified;
                    self.batch(
                        &mut events,
                        &round,
                        budget,
                        errors,
                        batch,
                        Dispatch::Recover,
                    )
                    .await?;
                } else {
                    events = replay.into_events();
                }
            }
            Start::Approve(pending, allow) => {
                let Some(Event::PendingApproval { id, calls }) = events.last() else {
                    return Err(Error::Config("approval expired".into()));
                };
                if self.id() != pending.conversation_id
                    || *id != pending.id
                    || *calls != pending.calls
                {
                    return Err(Error::Config(
                        "approval does not match pending calls".into(),
                    ));
                }
                let validated = Replay::inspect(&events)?;
                if validated.events() != events {
                    return Err(Error::Config(
                        "approval history requires reconciliation".into(),
                    ));
                }
                let (mut verified, batch) = validated.into_batch()?;
                verified.pop();
                let round = plugins.round(cfg, scope, &verified).await?;
                round.verify(&verified, batch.pending())?;
                events = verified;
                self.batch(
                    &mut events,
                    &round,
                    budget,
                    errors,
                    batch,
                    Dispatch::Approve(&pending, allow),
                )
                .await?;
            }
            Start::ClientResults(results) => {
                if let Some(Event::PendingApproval { id, calls }) = events.last() {
                    return Err(self.pending(id, calls));
                }
                let validated = Replay::inspect(&events)?;
                if validated.events() != events {
                    return Err(Error::Config(
                        "recover the history before supplying client results".into(),
                    ));
                }
                let (verified, batch) = validated.into_batch()?;
                let round = plugins.round(cfg, scope, &verified).await?;
                round.verify(&verified, batch.pending())?;
                events = verified;
                self.accept_client_results(&mut events, batch, results)
                    .await?;
            }
        }

        Ok((events, plugins))
    }
}
