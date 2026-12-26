//! Source admission estimates only. Actual bytes remain exclusively charged by
//! the connection ContentBudget and transferred by ContentWorkspace.
use super::SessionEvent;
use protocol::{BudgetExceeded, ContentBudget, ContentReservation, ContentWorkspace};
use std::sync::{Arc, Mutex};

type SampledChildEvent = (
    SessionEvent,
    Option<Arc<EventPresentation>>,
    usize,
    Vec<ContentReservation>,
);

pub struct EventProcessingEstimate {
    /// Simultaneously live content slots admitted on this exact source.
    pub workspace_items: usize,
    pub workspace_bytes: usize,
    /// Maximum additional retained translator state this event can introduce.
    pub retained_growth: usize,
}

pub(crate) const COMPLETION_NOTICE_BYTES: usize = 8192;
// One complete UTF-8 scalar past the notice cap preserves truncation truth.
pub(crate) const COMPLETION_SOURCE_TEXT_BYTES: usize = COMPLETION_NOTICE_BYTES + 4;
// ask_user creates a hyphenated UUID before accepting a waiting outcome.
pub(crate) const COMPLETION_QUESTION_ID_BYTES: usize = 36;

pub(crate) const COMPLETION_RESOURCE_ERROR: &str = "content budget exceeded";

/// Evaluate every terminal family that the actor can actually emit. Only one
/// bounded sample exists at a time, under the caller's sample reservation.
/// Steered is deliberately absent: it is a queue response, never TurnEnded.
fn completion_peak(
    prompt_id: &str,
    mut estimate: impl FnMut(SessionEvent) -> EventProcessingEstimate,
) -> (usize, usize) {
    let mut peak_items = 0;
    let mut peak_bytes = 0;
    for before_start in [false, true] {
        for family in 0..9 {
            let outcome = match family {
                0 => super::TurnOutcome::Completed {
                    final_text: "\0".repeat(COMPLETION_SOURCE_TEXT_BYTES),
                },
                1 => super::TurnOutcome::WaitingUser {
                    question_id: "q".repeat(COMPLETION_QUESTION_ID_BYTES),
                    message: "\0".repeat(COMPLETION_SOURCE_TEXT_BYTES),
                },
                2 => super::TurnOutcome::Error {
                    message: COMPLETION_RESOURCE_ERROR.to_owned(),
                },
                3 => super::TurnOutcome::RejectedInteraction {
                    code: i32::MIN,
                    message: COMPLETION_RESOURCE_ERROR.to_owned(),
                },
                4 => super::TurnOutcome::Cancelled,
                5 => super::TurnOutcome::Empty,
                6 => super::TurnOutcome::StationarityEnded,
                7 => super::TurnOutcome::PermissionDenied,
                _ => super::TurnOutcome::MaxTurnsReached { limit: u32::MAX },
            };
            let event = if before_start {
                SessionEvent::PromptCompletedBeforeStart {
                    prompt_id: prompt_id.to_owned(),
                    outcome,
                    report_idle: true,
                }
            } else {
                SessionEvent::TurnEnded {
                    report: None,
                    prompt_id: prompt_id.to_owned(),
                    outcome,
                }
            };
            let cost = estimate(event);
            peak_items = peak_items.max(cost.workspace_items);
            peak_bytes = peak_bytes.max(cost.workspace_bytes);
        }
    }
    (peak_items, peak_bytes)
}

/// An immutable, prepaid presentation snapshot. It never grants execution or
/// cancellation authority and never retains its manager or session handle.
pub struct PresentationAssociation {
    pub association: tools::SubagentAssociation,
    /// Frozen public journal mapping; never execution authority.
    pub projection_id: String,
    pub complete: bool,
    pub(crate) _holds: Vec<ContentReservation>,
}
pub(crate) type PresentationCache = Mutex<Option<Arc<PresentationAssociation>>>;
pub struct PresentationSource {
    pub(crate) source: protocol::DisplaySource,
    pub(crate) generation: u64,
    pub(crate) _hold: Option<ContentReservation>,
}
impl std::fmt::Debug for PresentationSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentationSource")
            .field("source", &self.source)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}
impl PresentationSource {
    pub fn display_source(&self) -> &protocol::DisplaySource {
        &self.source
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub(crate) fn belongs_to(&self, budget: &Arc<ContentBudget>) -> bool {
        self._hold
            .as_ref()
            .is_some_and(|hold| hold.belongs_to(budget))
    }

    pub(crate) fn bytes(source: &protocol::DisplaySource) -> usize {
        source
            .owner
            .session_id
            .len()
            .saturating_add(source.owner.executor_id.as_ref().map_or(0, String::len))
            .saturating_add(source.owner.turn_id.as_ref().map_or(0, String::len))
    }
}
pub struct EventPresentation {
    pub associations: Vec<Arc<PresentationAssociation>>,
    pub(crate) sources: Vec<Arc<PresentationSource>>,
    pub(crate) root_source: Option<Arc<PresentationSource>>,
    /// Source acceptance order, not a wire receipt: a newly prepared complete
    /// snapshot must fund first metadata before any subsequent cached source.
    pub metadata_changed: Vec<bool>,
    pub(crate) pending_caches: Vec<crate::subagents::manager::PreparedPresentationCache>,
    pub(crate) _metadata: ContentReservation,
}
impl EventPresentation {
    /// Retrieve the already-paid source of a child event without extending its
    /// lifetime. A weak association is valid only while the real sender or a
    /// queued event still owns that source.
    pub fn source_weak(
        &self,
        source: &protocol::DisplaySource,
        generation: u64,
    ) -> Option<std::sync::Weak<PresentationSource>> {
        self.sources
            .iter()
            .find(|candidate| {
                candidate.generation() == generation && candidate.display_source() == source
            })
            .map(Arc::downgrade)
    }

    pub(crate) fn commit(&self) {
        for cache in &self.pending_caches {
            cache.commit();
        }
    }
}
type PresentationProvider = dyn Fn(&SessionEvent, Option<&EventPresentation>) -> Result<Option<Arc<EventPresentation>>, ()>
    + Send
    + Sync;
enum PresentationProviderState {
    Disabled,
    Unavailable,
    Ready(Arc<PresentationProvider>, ContentReservation),
}
type Estimate = dyn Fn(
        &SessionEvent,
        usize,
        Option<&EventPresentation>,
        Option<&PresentationSource>,
    ) -> EventProcessingEstimate
    + Send
    + Sync;
#[derive(Default)]
struct Retained {
    live: usize,
    pending: usize,
    pending_claims: usize,
}

pub(crate) struct SourceAdmissionFailure {
    pub(crate) error: BudgetExceeded,
    pub(crate) pending_growth: usize,
    pub(crate) pending_claims: usize,
    pub(crate) retained_bytes: usize,
}

pub(crate) struct PresentationRoot {
    pub(crate) path: std::path::PathBuf,
    pub(crate) native: String,
    _hold: ContentReservation,
    _append: Arc<Mutex<chat::ProjectionAppendWorkspace>>,
}
enum PresentationRootState {
    Unbound,
    Unavailable(Option<Arc<PresentationRoot>>),
    Ready(Arc<PresentationRoot>),
}
pub struct EventProcessingAdmission {
    budget: Arc<ContentBudget>,
    output_capacity: tokio::sync::Notify,
    retained: Mutex<Retained>,
    estimate: Box<Estimate>,
    root: Mutex<PresentationRootState>,
    root_source: Mutex<Result<Option<super::events::EventSourceAccess>, ()>>,
    presentation: Mutex<PresentationProviderState>,
    _metadata: ContentReservation,
}
impl std::fmt::Debug for EventProcessingAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventProcessingAdmission")
            .finish_non_exhaustive()
    }
}
impl EventProcessingAdmission {
    pub(crate) fn output_capacity(&self) -> &tokio::sync::Notify {
        &self.output_capacity
    }

    pub(crate) fn notify_output_capacity(&self) {
        self.output_capacity.notify_waiters();
    }

    pub(crate) fn has_pending_claims(&self) -> bool {
        self.retained
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_claims
            > 0
    }

    /// Number of source claims still owned by a queue or consumer.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn pending_claims_for_test(&self) -> usize {
        self.retained
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_claims
    }

    pub fn new<F>(budget: Arc<ContentBudget>, estimate: F) -> Result<Arc<Self>, BudgetExceeded>
    where
        F: Fn(&SessionEvent, usize) -> EventProcessingEstimate + Send + Sync + 'static,
    {
        Self::new_with_presentation(budget, move |event, retained, _| estimate(event, retained))
    }
    pub fn new_with_presentation<F>(
        budget: Arc<ContentBudget>,
        estimate: F,
    ) -> Result<Arc<Self>, BudgetExceeded>
    where
        F: Fn(&SessionEvent, usize, Option<&EventPresentation>) -> EventProcessingEstimate
            + Send
            + Sync
            + 'static,
    {
        Self::new_with_presentation_source(budget, move |event, retained, presentation, _| {
            estimate(event, retained, presentation)
        })
    }
    /// Construct an estimator that can account for the frozen source before admission.
    pub fn new_with_presentation_source<F>(
        budget: Arc<ContentBudget>,
        estimate: F,
    ) -> Result<Arc<Self>, BudgetExceeded>
    where
        F: Fn(
                &SessionEvent,
                usize,
                Option<&EventPresentation>,
                Option<&PresentationSource>,
            ) -> EventProcessingEstimate
            + Send
            + Sync
            + 'static,
    {
        let metadata = budget.try_reserve(
            0,
            std::mem::size_of::<Self>()
                + std::mem::size_of::<F>()
                + 2 * std::mem::size_of::<usize>(),
        )?;
        Ok(Arc::new(Self {
            budget,
            output_capacity: tokio::sync::Notify::new(),
            retained: Mutex::new(Retained::default()),
            estimate: Box::new(estimate),
            root: Mutex::new(PresentationRootState::Unbound),
            root_source: Mutex::new(Ok(None)),
            presentation: Mutex::new(PresentationProviderState::Disabled),
            _metadata: metadata,
        }))
    }
    pub(crate) fn bind_root_source(
        &self,
        source: super::events::EventSourceAccess,
        budget: &Arc<ContentBudget>,
    ) {
        let mut slot = self.root_source.lock().unwrap_or_else(|e| e.into_inner());
        if !Arc::ptr_eq(&self.budget, budget) {
            *slot = Err(());
            return;
        }
        match &*slot {
            Ok(None) => *slot = Ok(Some(source)),
            Ok(Some(existing)) if existing.same_channel(&source) => {}
            _ => *slot = Err(()),
        }
    }
    fn root_source(&self) -> Result<Option<Arc<PresentationSource>>, ()> {
        let source = self
            .root_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        source
            .map(|source| source.root_snapshot(&self.budget))
            .transpose()
    }
    pub(crate) fn set_presentation_root(
        &self,
        path: &std::path::Path,
        native: &str,
    ) -> Result<(), ()> {
        let mut root = self.root.lock().unwrap_or_else(|e| e.into_inner());
        match &*root {
            PresentationRootState::Ready(existing)
                if existing.path == path && existing.native == native =>
            {
                return Ok(())
            }
            PresentationRootState::Ready(existing) => {
                // Preserve the previous actual scanner while rejecting reuse
                // of its admission for a different root identity.
                *root = PresentationRootState::Unavailable(Some(existing.clone()));
                return Err(());
            }
            PresentationRootState::Unavailable(Some(_)) => return Err(()),
            _ => {}
        }
        // A failed initial dependency prevents output/completion admission.
        // Pure no-output controls can still retire the existing session.
        *root = PresentationRootState::Unavailable(None);
        let hold = self
            .budget
            .try_reserve(
                0,
                std::mem::size_of::<PresentationRoot>()
                    + 2 * std::mem::size_of::<usize>()
                    + path.as_os_str().len()
                    + native.len(),
            )
            .map_err(|_| ())?;
        let append = chat::ProjectionJournal::open(path)
            .and_then(|journal| journal.prepare_append_workspace(&self.budget))
            .map_err(|_| ())?;
        *root = PresentationRootState::Ready(Arc::new(PresentationRoot {
            path: path.to_path_buf(),
            native: native.to_owned(),
            _hold: hold,
            _append: append,
        }));
        Ok(())
    }
    pub(crate) fn presentation_root(&self) -> Option<Arc<PresentationRoot>> {
        match &*self.root.lock().unwrap_or_else(|e| e.into_inner()) {
            PresentationRootState::Ready(root) => Some(root.clone()),
            _ => None,
        }
    }
    fn require_root_dependency(&self) -> Result<(), BudgetExceeded> {
        if self
            .root_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_ok()
            && !matches!(
                *self.root.lock().unwrap_or_else(|e| e.into_inner()),
                PresentationRootState::Unavailable(_)
            )
        {
            return Ok(());
        }
        let state = self.budget.snapshot();
        Err(BudgetExceeded {
            requested_items: 0,
            requested_bytes: 0,
            items: state.items,
            bytes: state.bytes,
            max_items: state.max_items,
            max_bytes: state.max_bytes,
        })
    }
    pub(crate) fn set_presentation_provider<F>(&self, provider: F)
    where
        F: Fn(
                &SessionEvent,
                Option<&EventPresentation>,
            ) -> Result<Option<Arc<EventPresentation>>, ()>
            + Send
            + Sync
            + 'static,
    {
        let bytes = std::mem::size_of::<F>().saturating_add(2 * std::mem::size_of::<usize>());
        let state = match self.budget.try_reserve(0, bytes) {
            Ok(hold) => PresentationProviderState::Ready(Arc::new(provider), hold),
            Err(_) => PresentationProviderState::Unavailable,
        };
        *self.presentation.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
    pub(crate) fn prepare_presentation(
        &self,
        event: &SessionEvent,
    ) -> Result<Option<Arc<EventPresentation>>, ()> {
        if !matches!(
            event,
            SessionEvent::SubagentUpdated { .. }
                | SessionEvent::SubagentStatusChanged { .. }
                | SessionEvent::SubagentTranscript { .. }
        ) {
            return Ok(None);
        }
        let provider = match &*self.presentation.lock().unwrap_or_else(|e| e.into_inner()) {
            PresentationProviderState::Disabled => return Ok(None),
            PresentationProviderState::Unavailable => return Err(()),
            PresentationProviderState::Ready(provider, hold) => {
                let _ = hold.bytes();
                provider.clone()
            }
        };
        provider(event, None)
    }
    fn combine_presentation(
        &self,
        event: &SessionEvent,
        inherited: Option<&EventPresentation>,
    ) -> Result<Option<Arc<EventPresentation>>, ()> {
        let provider = match &*self.presentation.lock().unwrap_or_else(|e| e.into_inner()) {
            PresentationProviderState::Disabled => return Ok(None),
            PresentationProviderState::Unavailable => return Err(()),
            PresentationProviderState::Ready(provider, _) => provider.clone(),
        };
        provider(event, inherited)
    }
    pub(crate) fn queue_allocation_bytes(&self, event: &SessionEvent) -> usize {
        let retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        let estimate = (self.estimate)(
            event,
            retained.live.saturating_add(retained.pending),
            None,
            None,
        );
        if estimate.workspace_bytes == 0 && estimate.retained_growth == 0 {
            return 0;
        }
        estimate
            .workspace_bytes
            .saturating_add(std::mem::size_of::<ProcessingClaim>())
            .saturating_add(
                std::mem::size_of::<ContentWorkspace>() + 2 * std::mem::size_of::<usize>(),
            )
    }
    pub(crate) fn terminal_bytes(&self, event: &SessionEvent) -> usize {
        (self.estimate)(event, 0, None, None).workspace_bytes
    }
    pub(crate) fn prepare_completion(
        &self,
        prompt_id: &str,
    ) -> Result<Arc<ContentWorkspace>, BudgetExceeded> {
        self.require_root_dependency()?;
        let source_bytes = std::mem::size_of::<SessionEvent>()
            .saturating_add(prompt_id.len())
            .saturating_add(COMPLETION_SOURCE_TEXT_BYTES)
            .saturating_add(COMPLETION_QUESTION_ID_BYTES);
        let sample = self.budget.try_reserve(0, source_bytes)?;
        let (items, processing) =
            completion_peak(prompt_id, |event| (self.estimate)(&event, 0, None, None));
        drop(sample);
        ContentWorkspace::reserve_with_items(
            &self.budget,
            1usize.saturating_add(items),
            processing.saturating_add(source_bytes),
        )
    }
    /// Publish actual state replacement before retiring its source token. Each
    /// consumer supplies its own previous value; there is no keyed side table.
    pub fn replace_retained(&self, previous: usize, current: usize) {
        let mut retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        retained.live = retained
            .live
            .checked_sub(previous)
            .expect("retained owner")
            .saturating_add(current);
    }
    #[cfg(test)]
    pub(crate) fn prepare(
        self: &Arc<Self>,
        event: &SessionEvent,
        presentation: Option<Arc<EventPresentation>>,
    ) -> Result<Option<ProcessingClaim>, BudgetExceeded> {
        self.prepare_fanout(event, presentation, 0, 0)
    }
    pub(crate) fn prepare_source(
        self: &Arc<Self>,
        event: &SessionEvent,
        presentation: Option<Arc<EventPresentation>>,
        source: Option<&PresentationSource>,
    ) -> Result<Option<ProcessingClaim>, SourceAdmissionFailure> {
        let extra = if matches!(
            event,
            SessionEvent::ImagesOmitted
                | SessionEvent::Notice { .. }
                | SessionEvent::Error { .. }
                | SessionEvent::CompactionFinished { .. }
        ) {
            source.map_or(0, |source| {
                chat::native_fallback_identity_bound(PresentationSource::bytes(&source.source))
            })
        } else {
            0
        };
        self.prepare_fanout_with_failure(event, presentation, extra, 0, source)
    }
    fn prepare_fanout(
        self: &Arc<Self>,
        event: &SessionEvent,
        presentation: Option<Arc<EventPresentation>>,
        fanout_bytes: usize,
        storage_growth: usize,
    ) -> Result<Option<ProcessingClaim>, BudgetExceeded> {
        self.prepare_fanout_with_failure(event, presentation, fanout_bytes, storage_growth, None)
            .map_err(|failure| failure.error)
    }
    fn prepare_fanout_with_failure(
        self: &Arc<Self>,
        event: &SessionEvent,
        presentation: Option<Arc<EventPresentation>>,
        fanout_bytes: usize,
        storage_growth: usize,
        source: Option<&PresentationSource>,
    ) -> Result<Option<ProcessingClaim>, SourceAdmissionFailure> {
        let mut retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        let retained_bytes = retained.live.saturating_add(retained.pending);
        let mut estimate = (self.estimate)(event, retained_bytes, presentation.as_deref(), source);
        estimate.workspace_bytes = estimate.workspace_bytes.saturating_add(fanout_bytes);
        estimate.retained_growth = estimate.retained_growth.saturating_add(storage_growth);
        if estimate.workspace_bytes == 0 && estimate.retained_growth == 0 && presentation.is_none()
        {
            return Ok(None);
        }
        let pending_growth = retained.pending;
        let pending_claims = retained.pending_claims;
        let failed = |error| SourceAdmissionFailure {
            error,
            pending_growth,
            pending_claims,
            retained_bytes,
        };
        self.require_root_dependency().map_err(failed)?;
        let metadata = self
            .budget
            .try_reserve(0, std::mem::size_of::<ProcessingClaim>())
            .map_err(failed)?;
        let workspace = ContentWorkspace::reserve_with_items(
            &self.budget,
            estimate.workspace_items,
            estimate.workspace_bytes,
        )
        .map_err(failed)?;
        retained.pending = retained.pending.saturating_add(estimate.retained_growth);
        retained.pending_claims = retained.pending_claims.saturating_add(1);
        Ok(Some(ProcessingClaim {
            admission: Some(self.clone()),
            growth: estimate.retained_growth,
            workspace,
            _metadata: Some(metadata),
            completion: None,
            presentation,
        }))
    }
}

/// Stable projection identity and the parent's estimator, without retaining a
/// manager or actor. Epoch, generation and turn remain exact-token authority.
pub struct ChildCompletionAdmission {
    processing: Arc<EventProcessingAdmission>,
    agent_id: String,
    native_id: String,
    correlation: super::AgentEventCorrelation,
    parent: Option<Arc<ChildCompletionAdmission>>,
    source: Mutex<Option<super::events::EventSourceAccess>>,
    presentation: Mutex<PresentationProviderState>,
    _metadata: ContentReservation,
}
impl std::fmt::Debug for ChildCompletionAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildCompletionAdmission")
            .finish_non_exhaustive()
    }
}
fn correlation_bytes(correlation: &super::AgentEventCorrelation) -> usize {
    correlation
        .root_session_id
        .len()
        .saturating_add(
            correlation
                .parent_session_id
                .as_ref()
                .map_or(0, String::len),
        )
        .saturating_add(correlation.session_id.len())
        .saturating_add(correlation.agent_path.len())
        .saturating_add(correlation.turn_id.as_ref().map_or(0, String::len))
        .saturating_add(correlation.tool_call_id.as_ref().map_or(0, String::len))
}
impl ChildCompletionAdmission {
    #[cfg(test)]
    pub(crate) fn new(
        processing: Arc<EventProcessingAdmission>,
        agent_id: &str,
        native_id: &str,
    ) -> Result<Arc<Self>, BudgetExceeded> {
        Self::new_with_correlation(
            processing,
            agent_id,
            native_id,
            super::AgentEventCorrelation::default(),
        )
    }
    pub(crate) fn new_with_correlation(
        processing: Arc<EventProcessingAdmission>,
        agent_id: &str,
        native_id: &str,
        correlation: super::AgentEventCorrelation,
    ) -> Result<Arc<Self>, BudgetExceeded> {
        let metadata = processing.budget.try_reserve(
            0,
            std::mem::size_of::<Self>()
                + 2 * std::mem::size_of::<usize>()
                + agent_id.len()
                + native_id.len()
                + correlation_bytes(&correlation),
        )?;
        Ok(Arc::new(Self {
            processing,
            agent_id: agent_id.to_owned(),
            native_id: native_id.to_owned(),
            correlation,
            parent: None,
            source: Mutex::new(None),
            presentation: Mutex::new(PresentationProviderState::Disabled),
            _metadata: metadata,
        }))
    }
    pub(crate) fn presentation_root(&self) -> Option<Arc<PresentationRoot>> {
        self.processing.presentation_root()
    }
    pub(crate) fn processing_admission(&self) -> Arc<EventProcessingAdmission> {
        self.processing.clone()
    }
    pub(crate) fn nested_with_correlation(
        parent: Arc<Self>,
        agent_id: &str,
        native_id: &str,
        correlation: super::AgentEventCorrelation,
    ) -> Result<Arc<Self>, BudgetExceeded> {
        let mut child = Self::new_with_correlation(
            parent.processing.clone(),
            agent_id,
            native_id,
            correlation,
        )?;
        Arc::get_mut(&mut child)
            .expect("new child admission")
            .parent = Some(parent);
        Ok(child)
    }
    pub(crate) fn bind_source(&self, source: super::events::EventSourceAccess) {
        *self.source.lock().unwrap_or_else(|e| e.into_inner()) = Some(source);
    }
    pub(crate) fn set_presentation_provider<F>(&self, provider: F)
    where
        F: Fn(
                &SessionEvent,
                Option<&EventPresentation>,
            ) -> Result<Option<Arc<EventPresentation>>, ()>
            + Send
            + Sync
            + 'static,
    {
        let bytes = std::mem::size_of::<F>().saturating_add(2 * std::mem::size_of::<usize>());
        *self.presentation.lock().unwrap_or_else(|e| e.into_inner()) =
            match self.processing.budget.try_reserve(0, bytes) {
                Ok(hold) => PresentationProviderState::Ready(Arc::new(provider), hold),
                Err(_) => PresentationProviderState::Unavailable,
            };
    }
    fn local_presentation(
        &self,
        event: &SessionEvent,
        inherited: Option<&EventPresentation>,
    ) -> Result<Option<Arc<EventPresentation>>, ()> {
        if !matches!(
            event,
            SessionEvent::SubagentUpdated { .. }
                | SessionEvent::SubagentStatusChanged { .. }
                | SessionEvent::SubagentTranscript { .. }
        ) {
            return Ok(None);
        }
        let provider = match &*self.presentation.lock().unwrap_or_else(|e| e.into_inner()) {
            PresentationProviderState::Disabled => return Ok(None),
            PresentationProviderState::Unavailable => return Err(()),
            PresentationProviderState::Ready(provider, _) => provider.clone(),
        };
        provider(event, inherited)
    }
    fn depth(&self) -> usize {
        self.parent
            .as_ref()
            .map_or(1, |p| p.depth().saturating_add(1))
    }
    fn correlation_for_event(
        &self,
        event: &SessionEvent,
        source: &PresentationSource,
    ) -> super::AgentEventCorrelation {
        let mut correlation = self.correlation.clone();
        correlation.turn_id = match event {
            SessionEvent::PromptStarted { prompt_id, .. }
            | SessionEvent::TurnEnded { prompt_id, .. } => Some(prompt_id.clone()),
            _ => source.source.owner.turn_id.clone(),
        };
        correlation.tool_call_id = match event {
            SessionEvent::ToolCallPrepared { call_id, .. }
            | SessionEvent::ToolStarted { call_id, .. }
            | SessionEvent::ToolFinished { call_id, .. } => Some(call_id.clone()),
            _ => None,
        };
        correlation
    }
    fn wrap_source(&self, event: SessionEvent, source: &PresentationSource) -> SessionEvent {
        let correlation = self.correlation_for_event(&event, source);
        SessionEvent::SubagentTranscript {
            agent_id: self.agent_id.clone(),
            generation: source.generation,
            written: None,
            source: Some(source.source.clone()),
            correlation,
            event: Box::new(event),
        }
    }
    /// Build the actual ancestor chain while source admission can still fail.
    /// Every source snapshot is read now; no construction-time epoch is reused.
    fn sample(
        &self,
        event: &SessionEvent,
        source: &Arc<PresentationSource>,
    ) -> Result<SampledChildEvent, ()> {
        let budget = &self.processing.budget;
        let depth = self.depth();
        if depth > 128 {
            return Err(());
        }
        let meta = budget
            .try_reserve(
                0,
                depth.saturating_mul(
                    std::mem::size_of::<Arc<PresentationSource>>()
                        + 2 * std::mem::size_of::<ContentReservation>(),
                ),
            )
            .map_err(|_| ())?;
        let mut guards = Vec::with_capacity(depth + 2);
        guards.push(meta);
        guards.push(
            budget
                .try_reserve(0, super::events::event_payload_bytes(event))
                .map_err(|_| ())?,
        );
        let mut event = event.clone();
        let mut sources = Vec::with_capacity(depth);
        let mut inherited: Option<Arc<EventPresentation>> = None;
        let mut current = Some(self);
        let mut fanout = 0usize;
        while let Some(context) = current {
            let presentation = context.local_presentation(&event, inherited.as_deref())?;
            if presentation.is_some() {
                inherited = presentation;
            }
            let snapshot = if sources.is_empty() {
                source.clone()
            } else {
                context
                    .source
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .ok_or(())?
                    .snapshot(budget)?
            };
            let correlation_slack = usize::from(snapshot.source.owner.turn_id.is_none()) * 64;
            let wrapper = std::mem::size_of::<SessionEvent>()
                .saturating_add(context.agent_id.len())
                .saturating_add(correlation_bytes(&context.correlation))
                .saturating_add(correlation_slack)
                .saturating_add(PresentationSource::bytes(&snapshot.source));
            guards.push(budget.try_reserve(0, wrapper).map_err(|_| ())?);
            event = context.wrap_source(event, &snapshot);
            // Each supervisor owns its own clone until the parent's real receipt.
            fanout = fanout
                .saturating_add(super::events::event_payload_bytes(&event))
                .saturating_add(correlation_slack);
            sources.push(snapshot);
            current = context.parent.as_deref();
        }
        let root_source = self.processing.root_source()?;
        let mut presentation = self
            .processing
            .combine_presentation(&event, inherited.as_deref())?;
        if presentation.is_none() {
            let metadata = budget
                .try_reserve(
                    0,
                    std::mem::size_of::<EventPresentation>()
                        + 2 * std::mem::size_of::<usize>()
                        + depth * std::mem::size_of::<Arc<PresentationSource>>(),
                )
                .map_err(|_| ())?;
            presentation = Some(Arc::new(EventPresentation {
                associations: Vec::new(),
                sources: Vec::new(),
                root_source: None,
                metadata_changed: Vec::new(),
                pending_caches: Vec::new(),
                _metadata: metadata,
            }));
        }
        let owned = Arc::get_mut(presentation.as_mut().expect("presentation")).ok_or(())?;
        owned.sources = sources;
        owned.root_source = root_source;
        Ok((event, presentation, fanout, guards))
    }
    pub(crate) fn prepare(
        &self,
        event: &SessionEvent,
        source: &Arc<PresentationSource>,
    ) -> Result<Option<ProcessingClaim>, ()> {
        if source.source.owner.session_id != self.native_id
            || !source.belongs_to(&self.processing.budget)
        {
            return Err(());
        }
        if !crate::subagents::manager::mirrored_child_event(event) {
            return Ok(None);
        }
        let (sample, presentation, fanout, _guards) = self.sample(event, source)?;
        let storage = crate::subagents::manager::supervisor_storage_bound(event);
        self.processing
            .prepare_fanout(
                &sample,
                presentation,
                fanout.saturating_add(storage).saturating_add(
                    crate::subagents::manager::supervisor_notice_bound(event, &self.agent_id),
                ),
                storage,
            )
            .map_err(|_| ())
    }
    fn wrap_chain(
        &self,
        mut event: SessionEvent,
        presentation: &EventPresentation,
    ) -> SessionEvent {
        let mut current = Some(self);
        for source in &presentation.sources {
            let context = current.expect("validated source chain");
            event = context.wrap_source(event, source);
            current = context.parent.as_deref();
        }
        debug_assert!(current.is_none());
        event
    }
    fn chain_wrapper_bytes(&self, presentation: &EventPresentation) -> usize {
        let mut current = Some(self);
        presentation.sources.iter().fold(0usize, |bytes, source| {
            let context = current.expect("validated source chain");
            current = context.parent.as_deref();
            bytes
                .saturating_add(std::mem::size_of::<SessionEvent>())
                .saturating_add(context.agent_id.len())
                .saturating_add(correlation_bytes(&context.correlation))
                .saturating_add(64)
                .saturating_add(PresentationSource::bytes(&source.source))
        })
    }
    fn fanout_bytes(&self, source_bytes: usize, presentation: &EventPresentation) -> usize {
        let mut current = Some(self);
        let mut payload = source_bytes;
        presentation.sources.iter().fold(0usize, |total, source| {
            let context = current.expect("validated source chain");
            current = context.parent.as_deref();
            payload = payload
                .saturating_add(std::mem::size_of::<SessionEvent>())
                .saturating_add(context.agent_id.len())
                .saturating_add(correlation_bytes(&context.correlation))
                .saturating_add(64)
                .saturating_add(PresentationSource::bytes(&source.source));
            total.saturating_add(payload)
        })
    }
    pub(crate) fn prepare_completion(
        &self,
        prompt_id: &str,
        source: &Arc<PresentationSource>,
    ) -> Result<(Arc<ContentWorkspace>, Option<Arc<EventPresentation>>), ()> {
        if source.source.owner.session_id != self.native_id
            || !source.belongs_to(&self.processing.budget)
        {
            return Err(());
        }
        self.processing.require_root_dependency().map_err(|_| ())?;
        let source_bytes = std::mem::size_of::<SessionEvent>()
            .saturating_add(prompt_id.len())
            .saturating_add(COMPLETION_SOURCE_TEXT_BYTES)
            .saturating_add(COMPLETION_QUESTION_ID_BYTES);
        let source_guard = self
            .processing
            .budget
            .try_reserve(0, source_bytes)
            .map_err(|_| ())?;
        let event = SessionEvent::TurnEnded {
            report: None,
            prompt_id: prompt_id.to_owned(),
            outcome: super::TurnOutcome::WaitingUser {
                question_id: "q".repeat(COMPLETION_QUESTION_ID_BYTES),
                message: "\0".repeat(COMPLETION_SOURCE_TEXT_BYTES),
            },
        };
        let (sample, presentation, fanout, guards) = self.sample(&event, source)?;
        drop(sample);
        let presentation = presentation.expect("source chain");
        let (items, processing) = completion_peak(prompt_id, |event| {
            (self.processing.estimate)(
                &self.wrap_chain(event, &presentation),
                0,
                Some(&presentation),
                None,
            )
        });
        let storage = crate::subagents::manager::supervisor_storage_bound(&event);
        let notice = crate::subagents::manager::supervisor_notice_bound(&event, &self.agent_id);
        drop((event, source_guard, guards));
        let workspace = ContentWorkspace::reserve_with_items(
            &self.processing.budget,
            self.depth().saturating_add(2).saturating_add(items),
            processing
                .saturating_add(source_bytes)
                .saturating_add(fanout)
                .saturating_add(storage)
                .saturating_add(notice),
        )
        .map_err(|_| ())?;
        Ok((workspace, Some(presentation)))
    }
    pub(crate) fn terminal_bytes(
        &self,
        event: &SessionEvent,
        workspace: &Arc<ContentWorkspace>,
        presentation: &EventPresentation,
    ) -> Result<usize, BudgetExceeded> {
        let source_bytes = super::events::event_payload_bytes(event);
        let sample_bytes = self
            .chain_wrapper_bytes(presentation)
            .saturating_add(source_bytes);
        workspace.ensure_available(sample_bytes)?;
        let sample_guard = workspace.take(0, sample_bytes)?;
        let sample = self.wrap_chain(event.clone(), presentation);
        let processing =
            (self.processing.estimate)(&sample, 0, Some(presentation), None).workspace_bytes;
        drop((sample, sample_guard));
        Ok(processing
            .saturating_add(self.fanout_bytes(source_bytes, presentation))
            .saturating_add(crate::subagents::manager::supervisor_storage_bound(event))
            .saturating_add(crate::subagents::manager::supervisor_notice_bound(
                event,
                &self.agent_id,
            )))
    }
}

/// One actual translator/state owner. Replacement removes its old footprint;
/// completed compaction summaries do not become permanent historical claims.
#[derive(Default)]
pub struct EventRetainedOwner {
    admission: std::sync::Weak<EventProcessingAdmission>,
    bytes: usize,
    storage: Option<ContentReservation>,
    prepared_storage: Option<ContentReservation>,
}
impl std::fmt::Debug for EventRetainedOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventRetainedOwner")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}
impl EventRetainedOwner {
    pub fn new(admission: Option<Arc<EventProcessingAdmission>>) -> Self {
        Self {
            admission: admission.as_ref().map(Arc::downgrade).unwrap_or_default(),
            bytes: 0,
            storage: None,
            prepared_storage: None,
        }
    }
    /// Keep an explicit ledger even when the source admission has already
    /// closed. A zero-byte reservation only anchors its real budget identity.
    pub fn new_funded(
        admission: Option<Arc<EventProcessingAdmission>>,
        budget: &Arc<ContentBudget>,
    ) -> Result<Self, BudgetExceeded> {
        let mut owner = Self::new(admission);
        owner.storage = Some(budget.try_reserve(0, 0)?);
        Ok(owner)
    }
    pub fn prepare_storage(&mut self, bound: usize) -> Result<(), BudgetExceeded> {
        self.prepare_storage_from(bound, None)
    }
    pub(crate) fn prepare_storage_from(
        &mut self,
        bound: usize,
        workspace: Option<&Arc<ContentWorkspace>>,
    ) -> Result<(), BudgetExceeded> {
        let admission = self.admission.upgrade();
        let budget = admission
            .as_ref()
            .map(|admission| admission.budget.clone())
            .or_else(|| self.storage.as_ref().map(|hold| hold.budget().clone()))
            .or_else(|| {
                self.prepared_storage
                    .as_ref()
                    .map(|hold| hold.budget().clone())
            });
        if let Some(budget) = &budget {
            if workspace.is_some_and(|workspace| !workspace.belongs_to(budget))
                || self
                    .storage
                    .as_ref()
                    .is_some_and(|hold| !hold.belongs_to(budget))
                || self
                    .prepared_storage
                    .as_ref()
                    .is_some_and(|hold| !hold.belongs_to(budget))
            {
                let state = budget.snapshot();
                return Err(BudgetExceeded {
                    requested_items: 0,
                    requested_bytes: bound,
                    items: state.items,
                    bytes: state.bytes,
                    max_items: state.max_items,
                    max_bytes: state.max_bytes,
                });
            }
        }
        if self
            .storage
            .as_ref()
            .is_some_and(|hold| hold.bytes() >= bound)
        {
            return Ok(());
        }
        // A real source workspace still pays after receiver EOF drops its
        // processing admission. Only the unbudgeted None/None path is legacy.
        // Keep old and replacement storage paid until the actual swap.
        self.prepared_storage = match workspace {
            Some(workspace) => Some(workspace.take(0, bound)?),
            None => budget
                .map(|budget| budget.try_reserve(0, bound))
                .transpose()?,
        };
        Ok(())
    }
    pub fn replace(&mut self, bytes: usize) {
        if let Some(mut guard) = self.prepared_storage.take().or_else(|| self.storage.take()) {
            let actual = guard
                .split(0, bytes)
                .expect("preflight covers actual retained storage");
            // Dropping the old storage follows actual state replacement. Both
            // guards carry at most a Weak return path to their source workspace.
            self.storage = Some(actual);
        }
        if let Some(admission) = self.admission.upgrade() {
            admission.replace_retained(self.bytes, bytes);
        }
        self.bytes = bytes;
    }
}
impl Drop for EventRetainedOwner {
    fn drop(&mut self) {
        self.replace(0);
    }
}

pub(crate) struct ProcessingClaim {
    pub(crate) admission: Option<Arc<EventProcessingAdmission>>,
    pub(crate) growth: usize,
    pub(crate) workspace: Arc<ContentWorkspace>,
    pub(crate) _metadata: Option<ContentReservation>,
    pub(crate) completion: Option<super::events::CompletionLease>,
    pub(crate) presentation: Option<Arc<EventPresentation>>,
}
impl Drop for ProcessingClaim {
    fn drop(&mut self) {
        if let Some(admission) = &self.admission {
            let mut retained = admission.retained.lock().unwrap_or_else(|e| e.into_inner());
            retained.pending = retained
                .pending
                .checked_sub(self.growth)
                .expect("exact source claim");
            retained.pending_claims = retained
                .pending_claims
                .checked_sub(1)
                .expect("exact source claim count");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session_event_channel, EventDeliveryPolicy};
    #[test]
    fn root_append_dependency_is_owned_before_full_budget_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("root.jsonl");
        let journal = chat::ProjectionJournal::open(&path).unwrap();
        let source = protocol::DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "root".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        journal
            .append_public(
                protocol::DisplayKind::Assistant,
                source.clone(),
                serde_json::json!({"text": "old".repeat(32 * 1024)}),
            )
            .unwrap();
        let budget = ContentBudget::new(32, 1024 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 64 * 1024,
                retained_growth: 0,
            })
            .unwrap();
        admission.set_presentation_root(&path, "root").unwrap();
        let baseline = budget.snapshot().bytes;
        admission.set_presentation_root(&path, "root").unwrap();
        assert_eq!(
            budget.snapshot().bytes,
            baseline,
            "same root setup is idempotent"
        );
        let source_work = ContentWorkspace::reserve(&budget, 64 * 1024).unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let payload = serde_json::json!({"text": "new"});
        let work = protocol::with_content_workspace_sync(Some(&source_work), || {
            journal.prepare_public_append(
                "new",
                protocol::DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
        })
        .expect("accepted source must not need to fund existing history again");
        journal
            .append_public_once_prepared(
                "new",
                protocol::DisplayKind::Assistant,
                &source,
                &payload,
                &work,
            )
            .unwrap();
        drop((pressure, source_work, admission));
        assert!(
            budget.snapshot().bytes > 0,
            "actual row retains the shared scanner"
        );
        drop(work);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn root_without_subagents_initializes_append_owner_before_actor_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let budget = ContentBudget::new(128, 1024 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 65536,
                retained_growth: 0,
            })
            .unwrap();
        let wiring = crate::SessionWiring::new(protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "test",
            "test",
        ))
        .with_subagents(false)
        .with_delivery_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let (sampler, _) = sampler::scripted_handle(Vec::new());
        let handle = crate::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(tools::AtomicPermission::deny_by_default()),
            wiring,
        );
        let root = admission
            .presentation_root()
            .expect("plain root initializes before any actor source");
        assert_eq!(root.path, path);
        assert!(budget.snapshot().bytes >= 32768 + 2048);
        let receiver = handle.subscribe().unwrap();
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop((receiver, handle, admission));
        assert!(
            budget.snapshot().bytes >= 32768 + 2048,
            "last actual root retains scanner"
        );
        drop(root);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn root_append_initialization_rejects_foreign_budget_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("root.jsonl");
        let budget = ContentBudget::new(32, 1024 * 1024);
        let make = |budget| {
            EventProcessingAdmission::new(budget, |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1,
                retained_growth: 0,
            })
            .unwrap()
        };
        let admission = make(budget.clone());
        admission.set_presentation_root(&path, "root").unwrap();
        let baseline = budget.snapshot().bytes;
        let other_budget = ContentBudget::new(32, 1024 * 1024);
        let other = make(other_budget.clone());
        assert!(other.set_presentation_root(&path, "root").is_err());
        assert!(other
            .prepare(&SessionEvent::TextDelta { text: "no".into() }, None)
            .is_err());
        assert!(other.prepare_completion("no").is_err());
        assert!(admission.set_presentation_root(&path, "different").is_err());
        assert_eq!(
            budget.snapshot().bytes,
            baseline,
            "poisoned identity preserves original owner"
        );
        assert!(admission
            .prepare(&SessionEvent::TextDelta { text: "no".into() }, None)
            .is_err());
        drop((admission, other));
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(other_budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn waiting_completion_keeps_question_identity_and_full_reply_under_pressure() {
        let budget = ContentBudget::new(8, 64 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        sender.prepare_completion("waiting").unwrap().commit();
        sender.set_turn_generation("waiting", 7);
        let before = budget.snapshot();
        let pressure = budget
            .try_reserve(
                before.max_items - before.items,
                before.max_bytes - before.bytes,
            )
            .unwrap();
        let question_id = uuid::Uuid::now_v7().to_string();
        let message = "question界".repeat(20_000);
        let outcome = crate::TurnOutcome::WaitingUser {
            question_id: question_id.clone(),
            message: message.clone(),
        };
        assert!(
            sender.send_turn_ended("waiting", &outcome).is_ok(),
            "accepted waiting terminal must use its completion owner"
        );
        let SessionEvent::TurnEnded {
            outcome:
                crate::TurnOutcome::WaitingUser {
                    question_id: actual_id,
                    message: actual,
                },
            ..
        } = receiver.recv().await.unwrap()
        else {
            panic!("waiting class");
        };
        assert_eq!(actual_id, question_id);
        assert!(actual.len() <= COMPLETION_SOURCE_TEXT_BYTES);
        assert!(message.starts_with(&actual));
        assert_eq!(
            outcome,
            crate::TurnOutcome::WaitingUser {
                question_id,
                message
            }
        );
        receiver.finish_write();
        drop((pressure, receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn prepared_notification_is_owned_before_commit_and_needs_no_new_quota() {
        let budget = ContentBudget::new(100, 32768);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 32,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot().bytes;
        let mut failure = None;
        let abandoned = tx
            .prepare_event(
                SessionEvent::TextDelta {
                    text: "not committed".into(),
                },
                &mut failure,
            )
            .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        drop(abandoned);
        assert_eq!(budget.snapshot().bytes, baseline);
        assert_eq!(admission.retained.lock().unwrap().pending, 0);
        let prepared = tx
            .prepare_event(
                SessionEvent::TextDelta {
                    text: "committed".into(),
                },
                &mut failure,
            )
            .unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        prepared.send(&mut failure).unwrap();
        assert!(failure.is_none());
        assert!(
            matches!(rx.recv().await, Some(SessionEvent::TextDelta { text }) if text == "committed")
        );
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        rx.finish_write_token(rx.last_write_token().unwrap());
        assert_eq!(admission.retained.lock().unwrap().pending, 0);
        drop(pressure);
        drop(rx);
        drop(tx);
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[tokio::test]
    async fn claims_follow_exact_tokens_and_rejection_leaves_no_growth() {
        let budget = ContentBudget::new(100, 32768);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, retained| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256 + retained,
                retained_growth: 32,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.send(SessionEvent::TextDelta {
            text: "first".into(),
        })
        .unwrap();
        tx.send(SessionEvent::TextDelta {
            text: "second".into(),
        })
        .unwrap();
        assert_eq!(admission.retained.lock().unwrap().pending, 64);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        assert!(tx
            .send(SessionEvent::TextDelta {
                text: "rejected".into()
            })
            .is_err());
        assert_eq!(admission.retained.lock().unwrap().pending, 64);
        drop(pressure);
        rx.recv().await.unwrap();
        let first = rx.last_write_token().unwrap();
        rx.recv().await.unwrap();
        let second = rx.last_write_token().unwrap();
        let workspace = rx.processing_workspace(Some(second)).unwrap();
        let owner = protocol::with_content_workspace(Some(workspace.clone()), async {
            budget.try_reserve(1, 128).unwrap()
        })
        .await;
        let mut retained = EventRetainedOwner::new(Some(admission.clone()));
        retained.replace(10);
        retained.replace(7);
        assert_eq!(admission.retained.lock().unwrap().live, 7);
        rx.finish_write_token(second);
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        rx.finish_write_token(second);
        assert_eq!(admission.retained.lock().unwrap().pending, 32);
        rx.finish_write_token(first);
        assert_eq!(admission.retained.lock().unwrap().pending, 0);
        retained.replace(0);
        assert_eq!(admission.retained.lock().unwrap().live, 0);
        drop(retained);
        drop(workspace);
        drop(rx);
        drop(tx);
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 128);
        drop(owner);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use crate::{session_event_channel, EventDeliveryPolicy, TurnOutcome};
    #[test]
    fn paid_source_root_binding_reuses_current_and_rejects_wrong_root_budget_or_closed() {
        let dir = tempfile::tempdir().unwrap();
        let make = |budget| {
            EventProcessingAdmission::new(budget, |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap()
        };
        let budget = ContentBudget::new(32, 128 * 1024);
        let admission = make(budget.clone());
        let (root, rx) = session_event_channel();
        root.bind_identity("root-session", "root-executor", &dir.path().join("root"), 4);
        let root = root.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let root = root.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let first = admission.root_source().unwrap().unwrap();
        let before = budget.snapshot();
        for _ in 0..20 {
            assert!(Arc::ptr_eq(
                &first,
                &admission.root_source().unwrap().unwrap()
            ));
        }
        assert_eq!(
            budget.snapshot(),
            before,
            "children reuse the same root snapshot instead of repeatedly deep cloning IDs"
        );
        assert_eq!(
            first.display_source().owner.executor_id.as_deref(),
            Some("root-executor")
        );
        let foreign = ContentBudget::new(32, 128 * 1024);
        let root = root.with_policy(EventDeliveryPolicy::ReliablePrepared(
            foreign.clone(),
            admission.clone(),
        ));
        assert!(admission.root_source().is_err());
        assert!(root.prepare_completion("invalid").is_err());
        assert_eq!(
            budget.snapshot(),
            before,
            "wrong budget cannot retire a live root source"
        );
        drop((root, rx, admission));
        assert!(budget.snapshot().bytes > 0);
        drop(first);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(foreign.snapshot().bytes, 0);

        let budget = ContentBudget::new(32, 128 * 1024);
        let admission = make(budget.clone());
        let (root, rx) = session_event_channel();
        let root = root.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let (other, other_rx) = session_event_channel();
        let other = other.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        assert!(
            admission.root_source().is_err(),
            "a different delivery root cannot overwrite the original weak binding"
        );
        assert!(other.prepare_completion("invalid").is_err());
        drop((root, rx, other, other_rx, admission));
        assert_eq!(budget.snapshot().bytes, 0);

        let budget = ContentBudget::new(32, 128 * 1024);
        let admission = make(budget.clone());
        let (root, rx) = session_event_channel();
        let root = root.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        drop(rx);
        assert!(
            admission.root_source().is_err(),
            "a closed root cannot fund a new child source"
        );
        drop((root, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn paid_source_started_terminal_keeps_accepted_slot_after_history_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(16, 128 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        tx.bind_identity("session", "executor", &dir.path().join("identity"), 4);
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.prepare_completion("rewind").unwrap().commit();
        assert!(tx.set_turn_generation("rewind", 9));
        tx.set_history_epoch(5);
        assert!(
            tx.set_turn_generation("rewind", 9),
            "same binding is idempotent and does not restamp the published source"
        );
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        tx.send_turn_ended("rewind", &TurnOutcome::Completed { final_text: "rewound".into() })
            .expect("the accepted started operation retains its terminal obligation after rewriting history");
        rx.recv().await.unwrap();
        let source = rx.last_source().unwrap();
        assert_eq!(source.display_source().history_epoch, 4);
        assert_eq!(source.generation(), 9);
        rx.finish_write();
        drop((source, pressure, tx, rx, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn paid_source_display_dto_uses_rewritten_epoch_in_same_running_operation() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(16, 128 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, rx) = session_event_channel();
        tx.bind_identity("session", "executor", &dir.path().join("identity"), 4);
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.prepare_completion("turn").unwrap().commit();
        assert!(tx.set_turn_generation("turn", 9));
        let scoped = tx.scoped_turn("turn", 9);
        tx.set_history_epoch(5);
        let super::super::events::DisplayAllocation {
            id,
            source,
            reservation,
            sender,
        } = scoped
            .display_id(protocol::DisplayKind::Thought)
            .expect("same running generation can produce a new display in rewritten history");
        assert_eq!(source.history_epoch, 5);
        assert_eq!(source.owner.executor_id.as_deref(), Some("executor"));
        drop((id, source, reservation, sender, scoped, tx, rx, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn display_envelope_keeps_allocated_epoch_across_intervening_rewrite() {
        for kind in [
            protocol::DisplayKind::Thought,
            protocol::DisplayKind::Assistant,
            protocol::DisplayKind::Compaction,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let budget = ContentBudget::new(32, 128 * 1024);
            let admission =
                EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                    workspace_items: 0,
                    workspace_bytes: 1024,
                    retained_growth: 0,
                })
                .unwrap();
            let (tx, mut rx) = session_event_channel();
            tx.bind_identity("session", "executor", &dir.path().join("identity"), 4);
            let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.clone(),
            ));
            tx.prepare_completion("turn").unwrap().commit();
            assert!(tx.set_turn_generation("turn", 9));
            let scoped = tx.scoped_turn("turn", 9);
            tx.set_history_epoch(5);
            let super::super::events::DisplayAllocation {
                id,
                source,
                reservation,
                sender,
            } = scoped.display_id(kind).unwrap();
            tx.set_history_epoch(6);
            let event = if kind == protocol::DisplayKind::Compaction {
                SessionEvent::CompactionStarted {
                    id,
                    epoch: source.history_epoch,
                    source,
                }
            } else {
                SessionEvent::DisplayStarted { id, kind, source }
            };
            let mut failure = None;
            sender
                .send_with_reservations(event, reservation.into_iter().collect(), &mut failure)
                .unwrap();
            let event = rx.recv().await.unwrap();
            let source = match event {
                SessionEvent::DisplayStarted { source, .. }
                | SessionEvent::CompactionStarted { source, .. } => source,
                _ => panic!("display event"),
            };
            let token = rx.last_write_token().unwrap();
            let envelope = rx.processing_source(Some(token)).unwrap();
            assert_eq!(
                envelope.display_source(),
                &source,
                "the exact token must describe its allocated DTO, not the latest global epoch"
            );
            assert_eq!(envelope.generation(), 9);
            assert_eq!(source.history_epoch, 5);
            rx.finish_write_token(token);
            drop((envelope, sender, scoped, tx, rx, admission));
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }

    #[tokio::test]
    async fn paid_source_actual_start_and_reads_need_no_new_quota_for_root_or_child() {
        for child in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let budget = ContentBudget::new(32, 256 * 1024);
            let admission =
                EventProcessingAdmission::new(budget.clone(), |event, _| EventProcessingEstimate {
                    workspace_items: 0,
                    workspace_bytes: if matches!(event, SessionEvent::HistoryPosition { .. }) {
                        0
                    } else {
                        1024
                    },
                    retained_growth: 0,
                })
                .unwrap();
            let session = "native-session".repeat(129);
            let executor = "actual-executor".repeat(193);
            let (tx, mut rx) = session_event_channel();
            tx.bind_identity(&session, &executor, &dir.path().join("identity"), 41);
            let tx = tx.with_policy(if child {
                EventDeliveryPolicy::ReliableCompletion(
                    budget.clone(),
                    ChildCompletionAdmission::new(admission.clone(), "agent", &session).unwrap(),
                )
            } else {
                EventDeliveryPolicy::ReliablePrepared(budget.clone(), admission.clone())
            });
            tx.prepare_completion("old").unwrap().commit();
            assert!(tx.set_turn_generation("old", 70));
            let old = tx.scoped_turn("old", 70);
            tx.prepare_completion("queued-new").unwrap().commit();
            tx.set_history_epoch(42);
            let state = budget.snapshot();
            let pressure = budget
                .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
                .unwrap();
            assert!(
                tx.set_turn_generation("queued-new", 71),
                "accepted start consumes its unique prepaid slot"
            );
            let state = budget.snapshot();
            let returned_unused = budget
                .try_reserve(0, state.max_bytes - state.bytes)
                .unwrap();
            let full = budget.snapshot();
            assert_eq!(full.bytes, full.max_bytes);
            assert_eq!(full.items, full.max_items);
            let new = tx.scoped_turn("queued-new", 71);
            let clone = new.clone();
            clone
                .send(SessionEvent::HistoryPosition {
                    before_assistant_ordinal: 0,
                })
                .unwrap();
            rx.recv().await.unwrap();
            let first = rx.last_source().unwrap();
            let token = rx.last_write_token();
            assert!(Arc::ptr_eq(&first, &rx.processing_source(token).unwrap()));
            assert!(Arc::ptr_eq(&first, &rx.last_source().unwrap()));
            let cross_thread = std::thread::spawn({
                let source = first.clone();
                move || source
            })
            .join()
            .unwrap();
            assert!(Arc::ptr_eq(&first, &cross_thread));
            assert_eq!(budget.snapshot(), full, "scope, clones, reads, cross-thread transfer and no-output controls allocate no budget");
            assert_eq!(first.display_source().owner.session_id, session);
            assert_eq!(
                first.display_source().owner.executor_id.as_deref(),
                Some(executor.as_str())
            );
            assert_eq!(
                first.display_source().owner.turn_id.as_deref(),
                Some("queued-new")
            );
            assert_eq!(first.display_source().history_epoch, 42);
            assert_eq!(first.generation(), 71);
            rx.finish_write();
            new.send_turn_ended("queued-new", &TurnOutcome::Cancelled)
                .unwrap();
            rx.recv().await.unwrap();
            let terminal = rx.last_source().unwrap();
            assert!(Arc::ptr_eq(&first, &terminal));
            if child {
                let presentation = rx.processing_presentation(rx.last_write_token()).unwrap();
                assert!(Arc::ptr_eq(&first, &presentation.sources[0]), "completion and actual consumer share the frozen source, including actual executor");
            }
            rx.finish_write();
            old.send_turn_ended("old", &TurnOutcome::Cancelled).unwrap();
            rx.recv().await.unwrap();
            let old_source = rx.last_source().unwrap();
            assert_eq!(old_source.display_source().history_epoch, 41);
            assert_eq!(old_source.generation(), 70);
            assert_eq!(
                old_source.display_source().owner.turn_id.as_deref(),
                Some("old")
            );
            assert!(!Arc::ptr_eq(&first, &old_source));
            rx.finish_write();
            drop((
                pressure,
                returned_unused,
                new,
                clone,
                old,
                tx,
                rx,
                admission,
                terminal,
                old_source,
            ));
            assert!(budget.snapshot().bytes >= session.len() + executor.len());
            drop(first);
            assert!(
                budget.snapshot().bytes >= session.len() + executor.len(),
                "cross-thread reader is a real last owner"
            );
            drop(cross_thread);
            assert_eq!(budget.snapshot().bytes, 0);
            assert_eq!(budget.snapshot().items, 0);
        }
    }

    #[tokio::test]
    async fn prepared_waiting_start_rebinds_root_and_child_at_full_budget() {
        for child in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let budget = ContentBudget::new(32, 256 * 1024);
            let admission =
                EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                    workspace_items: 0,
                    workspace_bytes: 1024,
                    retained_growth: 0,
                })
                .unwrap();
            let (tx, mut rx) = session_event_channel();
            tx.bind_identity("session", "executor", &dir.path().join("identity"), 9);
            let tx = tx.with_policy(if child {
                EventDeliveryPolicy::ReliableCompletion(
                    budget.clone(),
                    ChildCompletionAdmission::new(admission.clone(), "agent", "session").unwrap(),
                )
            } else {
                EventDeliveryPolicy::ReliablePrepared(budget.clone(), admission.clone())
            });
            tx.prepare_completion("answer").unwrap().commit();
            assert!(tx.can_set_turn_generation("answer"));
            let mut failure = None;
            let mut start = tx
                .prepare_turn_start(
                    "answer",
                    21,
                    SessionEvent::PromptStarted {
                        prompt_id: "answer".into(),
                        text: "answer".into(),
                        skill_name: None,
                    },
                    &mut failure,
                )
                .unwrap();
            assert!(start.can_bind_start("answer", 21));
            let state = budget.snapshot();
            let pressure = budget
                .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
                .unwrap();
            tx.set_history_epoch(10);
            assert!(tx.set_turn_generation("answer", 21));
            assert!(start.bind_committed_start("answer", 21));
            start
                .send(&mut failure)
                .expect("the exact pre-reserved start remains publishable at full quota");
            assert!(matches!(
                rx.recv().await,
                Some(SessionEvent::PromptStarted { .. })
            ));
            let first = rx.processing_source(rx.last_write_token()).unwrap();
            assert_eq!(first.display_source().history_epoch, 10);
            assert_eq!(first.generation(), 21);
            if child {
                let presentation = rx.processing_presentation(rx.last_write_token()).unwrap();
                assert!(Arc::ptr_eq(&first, &presentation.sources[0]));
            }
            rx.finish_write();
            let scoped = tx.scoped_turn("answer", 21);
            scoped
                .send_turn_ended("answer", &TurnOutcome::Cancelled)
                .unwrap();
            rx.recv().await.unwrap();
            let terminal = rx.processing_source(rx.last_write_token()).unwrap();
            assert!(
                Arc::ptr_eq(&first, &terminal),
                "start and completion retain the same committed source"
            );
            rx.finish_write();
            drop((pressure, first, terminal, scoped, tx, rx, admission));
            assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
        }
    }

    #[test]
    fn paid_source_prepared_terminal_cannot_publish_or_mutate_a_started_slot() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(16, 512 * 1024 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let child = ChildCompletionAdmission::new(admission.clone(), "child", "session").unwrap();
        let (tx, rx) = session_event_channel();
        tx.bind_identity("session", "executor", &dir.path().join("identity"), 4);
        let tx = tx.with_policy(EventDeliveryPolicy::ReliableCompletion(
            budget.clone(),
            child,
        ));
        tx.prepare_completion("running").unwrap().commit();
        assert!(tx.set_turn_generation("running", 11));
        let running = tx.scoped_turn("running", 11);
        tx.prepare_completion("queued").unwrap().commit();
        let accepted = budget.snapshot();
        let pressure = budget
            .try_reserve(
                accepted.max_items - accepted.items,
                accepted.max_bytes - accepted.bytes,
            )
            .unwrap();
        let before = budget.snapshot();
        assert_eq!(
            (before.items, before.bytes),
            (before.max_items, before.max_bytes)
        );
        let mut failure = None;
        let prepared = tx
            .prepare_event(
                SessionEvent::PromptCompletedBeforeStart {
                    prompt_id: "queued".into(),
                    outcome: TurnOutcome::Cancelled,
                    report_idle: false,
                },
                &mut failure,
            )
            .unwrap();
        assert!(
            !tx.set_turn_generation("queued", 12),
            "a leased completion is not an unpublished start owner"
        );
        assert!(!tx.set_turn_generation("missing", 13));
        drop(prepared);
        assert_eq!(
            budget.snapshot(),
            before,
            "failed enqueue rollback restores the same ownership without a ghost"
        );
        assert!(
            tx.set_turn_generation("queued", 12),
            "rollback restores unique presentation and unpublished slot"
        );
        assert!(
            running
                .send_turn_ended("running", &TurnOutcome::Cancelled)
                .is_ok(),
            "attempted starts cannot change old worker identity"
        );
        drop((running, tx, rx, admission, pressure));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn paid_source_display_dto_refuses_copy_without_room() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(16, 128 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.bind_identity("session", "executor", &dir.path().join("identity"), 4);
        tx.prepare_completion("turn").unwrap().commit();
        assert!(tx.set_turn_generation("turn", 7));
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        assert!(tx.display_id(protocol::DisplayKind::Thought).is_err(),
            "an independently owned DisplaySource DTO must reserve before cloning its identity strings");
        drop((pressure, tx, rx, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn paid_source_rejects_actual_long_identity_before_completion_acceptance() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(8, 64 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.bind_identity(
            &"session".repeat(16_000),
            &"executor".repeat(16_000),
            &dir.path().join("identity"),
            4,
        );
        let baseline = budget.snapshot();
        let denied = tx.prepare_completion("queued");
        assert!(
            denied.is_err(),
            "actual source strings must be funded before acceptance, without assuming UUID length"
        );
        assert_eq!(
            budget.snapshot(),
            baseline,
            "failed admission leaves no ghost completion or source owner"
        );
        tx.bind_identity("session", "executor", &dir.path().join("identity"), 4);
        drop(tx.prepare_completion("queued").unwrap());
        assert_eq!(budget.snapshot(), baseline);
        drop((tx, rx, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn paid_source_last_reader_keeps_identity_owner_after_token_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(8, 128 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.bind_identity(
            &"s".repeat(4096),
            &"e".repeat(8192),
            &dir.path().join("identity"),
            4,
        );
        tx.prepare_completion("accepted").unwrap().commit();
        tx.set_turn_generation("accepted", 17);
        let scoped = tx.scoped_turn("accepted", 17);
        scoped
            .send_turn_ended("accepted", &TurnOutcome::Cancelled)
            .unwrap();
        rx.recv().await.unwrap();
        let source = rx.last_source().unwrap();
        rx.finish_write();
        drop((rx, scoped, tx, admission));
        assert!(
            budget.snapshot().bytes >= 4096 + 8192 + 8,
            "last reader owns real source strings even after the exact write token retires"
        );
        drop(source);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn paid_source_before_start_uses_accepted_epoch_without_rewriting_running_source() {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(16, 128 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.bind_identity(
            "session",
            "actual-executor",
            &dir.path().join("identity"),
            4,
        );
        tx.prepare_completion("queued-old").unwrap().commit();
        tx.set_history_epoch(5);
        tx.prepare_completion("running").unwrap().commit();
        tx.set_turn_generation("running", 23);
        let running = tx.scoped_turn("running", 23);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        tx.send(SessionEvent::PromptCompletedBeforeStart {
            prompt_id: "queued-old".into(), outcome: TurnOutcome::Cancelled, report_idle: false,
        }).expect("accepted before-start terminal must progress at full bytes and items across epoch change");
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::PromptCompletedBeforeStart { .. })
        ));
        let queued = rx.last_source().unwrap();
        assert_eq!(
            queued.display_source().owner.turn_id.as_deref(),
            Some("queued-old")
        );
        assert_eq!(queued.display_source().history_epoch, 4);
        rx.finish_write();
        running
            .send_turn_ended("running", &TurnOutcome::Cancelled)
            .unwrap();
        rx.recv().await.unwrap();
        let current = rx.last_source().unwrap();
        assert_eq!(
            current.display_source().owner.turn_id.as_deref(),
            Some("running")
        );
        assert_eq!(current.display_source().history_epoch, 5);
        assert_eq!(current.generation(), 23);
        rx.finish_write();
        drop((pressure, queued, current, running, tx, rx, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn completion_detail_preserves_class_and_normal_text_before_resource_fallback() {
        for rejected in [false, true] {
            for oversized in [false, true] {
                let budget = ContentBudget::new(8, 64 * 1024);
                let admission =
                    EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                        workspace_items: 0,
                        workspace_bytes: 1024,
                        retained_growth: 0,
                    })
                    .unwrap();
                let (tx, mut rx) = session_event_channel();
                let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
                    budget.clone(),
                    admission.clone(),
                ));
                tx.prepare_completion("detail").unwrap().commit();
                tx.set_turn_generation("detail", 5);
                let state = budget.snapshot();
                let pressure = budget
                    .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
                    .unwrap();
                let message = if oversized {
                    "detail".repeat(32 * 1024)
                } else {
                    "normal provider detail".to_owned()
                };
                let outcome = if rejected {
                    TurnOutcome::RejectedInteraction {
                        code: -32017,
                        message: message.clone(),
                    }
                } else {
                    TurnOutcome::Error {
                        message: message.clone(),
                    }
                };
                tx.send_turn_ended("detail", &outcome).unwrap();
                let SessionEvent::TurnEnded {
                    outcome: actual, ..
                } = rx.recv().await.unwrap()
                else {
                    panic!("terminal")
                };
                let expected = if oversized {
                    COMPLETION_RESOURCE_ERROR.to_owned()
                } else {
                    message.clone()
                };
                assert_eq!(
                    actual,
                    if rejected {
                        TurnOutcome::RejectedInteraction {
                            code: -32017,
                            message: expected,
                        }
                    } else {
                        TurnOutcome::Error { message: expected }
                    }
                );
                assert_eq!(
                    outcome,
                    if rejected {
                        TurnOutcome::RejectedInteraction {
                            code: -32017,
                            message,
                        }
                    } else {
                        TurnOutcome::Error { message }
                    }
                );
                drop(pressure);
                rx.finish_write();
                drop(rx);
                drop(tx);
                drop(admission);
                assert_eq!(budget.snapshot().bytes, 0);
                assert_eq!(budget.snapshot().items, 0);
            }
        }
    }

    #[tokio::test]
    async fn bg_contract_prepared_completion_funds_report_and_keeps_terminal_under_pressure() {
        for expected in [
            TurnOutcome::Cancelled,
            TurnOutcome::Error {
                message: "model request failed".into(),
            },
            TurnOutcome::RejectedInteraction {
                code: 409,
                message: "interaction rejected".into(),
            },
        ] {
            for exhaust in [false, true] {
                let budget = ContentBudget::new(8, 128 * 1024);
                let admission = EventProcessingAdmission::new(budget.clone(), |event, _| {
                    EventProcessingEstimate {
                        workspace_items: 4,
                        workspace_bytes: if matches!(
                            event,
                            SessionEvent::TurnEnded {
                                report: Some(_),
                                ..
                            }
                        ) {
                            32 * 1024
                        } else {
                            1024
                        },
                        retained_growth: 0,
                    }
                })
                .unwrap();
                let (tx, mut rx) = session_event_channel();
                let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
                    budget.clone(),
                    admission,
                ));
                tx.prepare_completion("task").unwrap().commit();
                tx.set_turn_generation("task", 1);
                let (reply, receipt) = tokio::sync::oneshot::channel();
                tx.downgrade().subscribe_report("task", reply);
                let state = budget.snapshot();
                let pressure = {
                    budget
                        .try_reserve(
                            state.max_items - state.items,
                            if exhaust {
                                state.max_bytes - state.bytes
                            } else {
                                0
                            },
                        )
                        .unwrap()
                };
                let report = Arc::new(protocol::BackgroundTaskReport {
                    owner_agent_path: "/root".into(),
                    reason: Some(protocol::BackgroundReportReason::ReminderLimit),
                    ..Default::default()
                });
                tx.send_turn_ended_with_report("task", &expected, Some(report.clone()))
                    .unwrap();
                assert!(Arc::ptr_eq(&receipt.await.unwrap().unwrap(), &report));
                let Some(SessionEvent::TurnEnded {
                    outcome,
                    report: projected,
                    ..
                }) = rx.recv().await
                else {
                    panic!("accepted terminal lost");
                };
                assert_eq!(outcome, expected);
                if exhaust {
                    assert!(projected.is_none());
                } else {
                    assert!(Arc::ptr_eq(&projected.unwrap(), &report));
                }
                let workspace = rx.processing_workspace(rx.last_write_token()).unwrap();
                let projection = workspace.take(4, 0).expect("projection slots were prepaid");
                drop((projection, workspace));
                rx.finish_write();
                drop((pressure, tx));
                assert!(rx.recv().await.is_none());
                drop(rx);
                assert_eq!(budget.snapshot().items, 0);
                assert_eq!(budget.snapshot().bytes, 0);
            }
        }
    }

    #[tokio::test]
    async fn accepted_completion_keeps_its_source_item_when_items_are_full() {
        let budget = ContentBudget::new(4, 64 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |_, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        tx.prepare_completion("accepted").unwrap().commit();
        tx.set_turn_generation("accepted", 1);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        tx.send_turn_ended("accepted", &TurnOutcome::Cancelled)
            .expect("accepted turn owns its terminal source slot before admission");
        assert!(matches!(
            rx.recv().await,
            Some(SessionEvent::TurnEnded {
                outcome: TurnOutcome::Cancelled,
                ..
            })
        ));
        let token = rx.last_write_token().unwrap();
        let workspace = rx.processing_workspace(Some(token)).unwrap();
        let before = budget.snapshot();
        assert_eq!(before.items, before.max_items);
        drop(pressure);
        rx.finish_write_token(token);
        drop(workspace);
        drop(rx);
        drop(tx);
        drop(admission);
        assert_eq!(budget.snapshot().items, 0);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn completion_funding_rejects_stale_generation_and_holds_exact_written_token() {
        let budget = ContentBudget::new(100, 64 * 1024);
        let admission =
            EventProcessingAdmission::new(budget.clone(), |event, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: if matches!(event, SessionEvent::TurnEnded { .. }) {
                    1024
                } else {
                    0
                },
                retained_growth: 0,
            })
            .unwrap();
        let (tx, mut rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let baseline = budget.snapshot().bytes;
        let abandoned = tx.prepare_completion("abandoned").unwrap();
        assert!(budget.snapshot().bytes > baseline);
        drop(abandoned);
        assert_eq!(budget.snapshot().bytes, baseline);
        tx.prepare_completion("one").unwrap().commit();
        assert!(tx.prepare_completion("one").is_err());
        tx.set_turn_generation("one", 1);
        let before = budget.snapshot().bytes;
        let stale = tx.scoped_turn("one", 0);
        assert!(
            stale
                .send_turn_ended("one", &TurnOutcome::Cancelled)
                .is_err(),
            "stale generation must not synthesize or borrow a completion owner"
        );
        assert_eq!(budget.snapshot().bytes, before);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let full_text = "界".repeat(6000);
        let outcome = TurnOutcome::Completed {
            final_text: full_text.clone(),
        };
        tx.send_turn_ended("one", &outcome).unwrap();
        let event = rx.recv().await.unwrap();
        let SessionEvent::TurnEnded {
            outcome: TurnOutcome::Completed { final_text },
            ..
        } = event
        else {
            panic!("completed terminal")
        };
        assert_eq!(final_text.len(), 8193);
        assert_eq!(&full_text[..8190], &final_text[..8190]);
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: full_text
            }
        );
        let token = rx.last_write_token().unwrap();
        let workspace = rx.processing_workspace(Some(token)).unwrap();
        let wire = protocol::with_content_workspace(Some(workspace.clone()), async {
            budget.try_reserve(1, 100).unwrap()
        })
        .await;
        assert!(tx.send_turn_ended("one", &TurnOutcome::Cancelled).is_err());
        drop(pressure);
        assert!(budget.snapshot().bytes > baseline);
        rx.finish_write_token(token);
        drop(workspace);
        drop(rx);
        drop(tx);
        drop(stale);
        drop(admission);
        assert_eq!(budget.snapshot().bytes, 100);
        drop(wire);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
