//! Shared diagnostic sources. Formatting is an explicit native boundary;
//! connected owners share the original paid source rather than its String.

use std::fmt;
use std::io;
use std::sync::{Arc, OnceLock};

use protocol::{BudgetExceeded, ContentBudget, ContentReservation, ContentWorkspace};

fn saved(storage: Option<ContentReservation>) -> OnceLock<ContentReservation> {
    let slot = OnceLock::new();
    if let Some(storage) = storage {
        let _ = slot.set(storage);
    }
    slot
}
fn mismatch(budget: &Arc<ContentBudget>, items: usize, bytes: usize) -> BudgetExceeded {
    let state = budget.snapshot();
    BudgetExceeded {
        requested_items: items,
        requested_bytes: bytes,
        items: state.items,
        bytes: state.bytes,
        max_items: state.max_items,
        max_bytes: state.max_bytes,
    }
}
fn attach(
    slot: &OnceLock<ContentReservation>,
    workspace: &Arc<ContentWorkspace>,
    budget: &Arc<ContentBudget>,
    items: usize,
    bytes: usize,
) -> Result<(), BudgetExceeded> {
    if !workspace.belongs_to(budget) {
        return Err(mismatch(budget, items, bytes));
    }
    if let Some(storage) = slot.get() {
        return if Arc::ptr_eq(storage.budget(), budget) {
            Ok(())
        } else {
            Err(mismatch(budget, items, bytes))
        };
    }
    let extra = workspace.prepare_capacity(items, bytes)?;
    workspace.supply(extra);
    let guard = workspace.take(items, bytes)?;
    if let Err(guard) = slot.set(guard.into_storage()) {
        drop(guard);
        if !Arc::ptr_eq(
            slot.get().expect("the winning original owner").budget(),
            budget,
        ) {
            return Err(mismatch(budget, items, bytes));
        }
    }
    Ok(())
}

enum Source {
    Static(&'static str),
    Os(io::Error),
    Text(PaidDiagnosticText),
}
struct Inner {
    source: Source,
    context: Option<DiagnosticContext>,
    // The source is destroyed before its allocation reservation.
    storage: OnceLock<ContentReservation>,
}

struct ContextInner {
    text: String,
    storage: OnceLock<ContentReservation>,
}
/// A single paid context shared by all failures of the same actual child.
#[derive(Clone)]
pub struct DiagnosticContext(Arc<ContextInner>);
impl DiagnosticContext {
    pub fn prepare(
        text: &str,
        budget: Option<&Arc<ContentBudget>>,
    ) -> Result<Self, BudgetExceeded> {
        let bytes =
            std::mem::size_of::<ContextInner>() + 2 * std::mem::size_of::<usize>() + text.len();
        let storage = budget
            .map(|budget| budget.try_reserve(1, bytes))
            .transpose()?;
        Ok(Self(Arc::new(ContextInner {
            text: text.to_owned(),
            storage: saved(storage.map(ContentReservation::into_storage)),
        })))
    }
    pub fn validate_budget(&self, budget: &Arc<ContentBudget>) -> Result<(), BudgetExceeded> {
        if self
            .0
            .storage
            .get()
            .is_some_and(|guard| !Arc::ptr_eq(guard.budget(), budget))
        {
            return Err(mismatch(budget, 1, self.allocation_bytes()));
        }
        Ok(())
    }
    pub fn allocation_bytes(&self) -> usize {
        std::mem::size_of::<ContextInner>()
            + 2 * std::mem::size_of::<usize>()
            + self.0.text.capacity()
    }
    pub fn admit_native_in(
        &self,
        workspace: &Arc<ContentWorkspace>,
        budget: &Arc<ContentBudget>,
    ) -> Result<(), BudgetExceeded> {
        self.validate_budget(budget)?;
        attach(
            &self.0.storage,
            workspace,
            budget,
            1,
            self.allocation_bytes(),
        )
    }
    pub fn as_str(&self) -> &str {
        &self.0.text
    }
    pub fn belongs_to(&self, budget: &Arc<ContentBudget>) -> bool {
        self.0
            .storage
            .get()
            .is_some_and(|storage| Arc::ptr_eq(storage.budget(), budget))
    }
}
impl fmt::Debug for DiagnosticContext {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("DiagnosticContext")
            .field("bytes", &self.0.text.len())
            .finish_non_exhaustive()
    }
}

/// An existing diagnostic body whose actual allocation is already funded.
/// Acquiring a native-owned input moves that same String; `copy` funds first.
pub struct PaidDiagnosticText {
    text: String,
    storage: Option<ContentReservation>,
}
impl PaidDiagnosticText {
    pub fn take_native(
        text: String,
        budget: Option<&Arc<ContentBudget>>,
    ) -> Result<Self, (BudgetExceeded, String)> {
        let storage = match budget
            .map(|budget| budget.try_reserve(1, text.capacity()))
            .transpose()
        {
            Ok(storage) => storage,
            Err(error) => return Err((error, text)),
        };
        Ok(Self {
            text,
            storage: storage.map(ContentReservation::into_storage),
        })
    }
    pub fn copy(text: &str, budget: Option<&Arc<ContentBudget>>) -> Result<Self, BudgetExceeded> {
        let storage = budget
            .map(|budget| budget.try_reserve(1, text.len()))
            .transpose()?;
        Ok(Self {
            text: text.to_owned(),
            storage: storage.map(ContentReservation::into_storage),
        })
    }
    pub fn as_str(&self) -> &str {
        &self.text
    }
    pub fn capacity(&self) -> usize {
        self.text.capacity()
    }
}
impl fmt::Debug for PaidDiagnosticText {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PaidDiagnosticText")
            .field("bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

/// Admission for the exact Arc node, obtained before its source operation.
/// There is no maximum-text padding: dynamic bodies carry their own original
/// source reservation, while OS codes and static messages need no text copy.
pub struct PreparedDiagnostic {
    context: Option<DiagnosticContext>,
    storage: Option<ContentReservation>,
}
impl PreparedDiagnostic {
    pub fn prepare(budget: Option<&Arc<ContentBudget>>) -> Result<Self, BudgetExceeded> {
        let bytes = std::mem::size_of::<Inner>() + 2 * std::mem::size_of::<usize>();
        let storage = budget
            .map(|budget| budget.try_reserve(1, bytes))
            .transpose()?;
        Ok(Self {
            context: None,
            storage,
        })
    }
    pub fn allocation_bytes() -> usize {
        std::mem::size_of::<Inner>() + 2 * std::mem::size_of::<usize>()
    }
    pub fn prepare_in(workspace: &Arc<ContentWorkspace>) -> Result<Self, BudgetExceeded> {
        Ok(Self {
            context: None,
            storage: Some(workspace.take(1, Self::allocation_bytes())?),
        })
    }
    pub fn with_context(
        mut self,
        context: DiagnosticContext,
    ) -> Result<Self, (Self, DiagnosticContext)> {
        let same = match (&self.storage, context.0.storage.get()) {
            (Some(node), Some(context)) => Arc::ptr_eq(node.budget(), context.budget()),
            (None, None) => true,
            _ => false,
        };
        if !same {
            return Err((self, context));
        }
        self.context = Some(context);
        Ok(self)
    }
    pub fn static_error(self, text: &'static str) -> Diagnostic {
        Diagnostic(Arc::new(Inner {
            source: Source::Static(text),
            context: self.context,
            storage: saved(self.storage.map(ContentReservation::into_storage)),
        }))
    }
    /// Real OS errors contain their OS code rather than an arbitrary Custom
    /// box. Return a Custom unchanged: the typed shell cannot fund its body.
    pub fn os_error(self, error: io::Error) -> Result<Diagnostic, (Self, io::Error)> {
        if error.raw_os_error().is_none() {
            return Err((self, error));
        }
        Ok(Diagnostic(Arc::new(Inner {
            source: Source::Os(error),
            context: self.context,
            storage: saved(self.storage.map(ContentReservation::into_storage)),
        })))
    }
    pub fn text_error(
        self,
        text: PaidDiagnosticText,
    ) -> Result<Diagnostic, (Self, PaidDiagnosticText)> {
        let same = match (&self.storage, &text.storage) {
            (Some(node), Some(body)) => Arc::ptr_eq(node.budget(), body.budget()),
            (None, None) => true,
            _ => false,
        };
        if !same {
            return Err((self, text));
        }
        Ok(Diagnostic(Arc::new(Inner {
            source: Source::Text(text),
            context: self.context,
            storage: saved(self.storage.map(ContentReservation::into_storage)),
        })))
    }
}

/// The original source survives cache/watch/collector copies as one Arc.
#[derive(Clone)]
pub struct Diagnostic(Arc<Inner>);
impl Diagnostic {
    pub fn validate_budget(&self, budget: &Arc<ContentBudget>) -> Result<(), BudgetExceeded> {
        if self
            .0
            .storage
            .get()
            .is_some_and(|guard| !Arc::ptr_eq(guard.budget(), budget))
        {
            return Err(mismatch(budget, 1, self.retained_allocation_bytes()));
        }
        if let Some(context) = &self.0.context {
            context.validate_budget(budget)?;
        }
        if let Source::Text(text) = &self.0.source {
            if text
                .storage
                .as_ref()
                .is_some_and(|guard| !Arc::ptr_eq(guard.budget(), budget))
            {
                return Err(mismatch(budget, 1, text.capacity()));
            }
        }
        Ok(())
    }
    /// Bind the original legacy allocation at its first connected handoff.
    /// The body and every original reader remain the same object; validation
    /// precedes the already-funded fast path, including the foreign ledger case.
    pub fn admit_native_in(
        &self,
        workspace: &Arc<ContentWorkspace>,
        budget: &Arc<ContentBudget>,
    ) -> Result<(), BudgetExceeded> {
        self.validate_budget(budget)?;
        if let Some(context) = &self.0.context {
            context.admit_native_in(workspace, budget)?;
        }
        let (items, bytes) = match &self.0.source {
            Source::Text(text) if text.storage.is_none() => {
                (2, Self::node_bytes() + text.capacity())
            }
            _ => (1, Self::node_bytes()),
        };
        attach(&self.0.storage, workspace, budget, items, bytes)
    }
    fn node_bytes() -> usize {
        std::mem::size_of::<Inner>() + 2 * std::mem::size_of::<usize>()
    }
    pub fn text(&self) -> Option<&str> {
        match &self.0.source {
            Source::Static(text) => Some(text),
            Source::Text(text) => Some(text.as_str()),
            Source::Os(_) => None,
        }
    }
    pub fn context(&self) -> Option<&str> {
        self.0.context.as_ref().map(DiagnosticContext::as_str)
    }
    pub fn retained_allocation_bytes(&self) -> usize {
        std::mem::size_of::<Inner>()
            + 2 * std::mem::size_of::<usize>()
            + match &self.0.source {
                Source::Text(text) => text.capacity(),
                _ => 0,
            }
    }
    /// Identity of one original failure, never equality of its rendered text.
    pub fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Explicit public/native transfer. Connected code must retain `Diagnostic`
    /// through its owned result instead of materializing this independent copy.
    pub fn native_message(&self) -> String {
        match &self.0.source {
            Source::Static(text) => (*text).to_owned(),
            Source::Text(text) => text.as_str().to_owned(),
            Source::Os(error) => error.to_string(),
        }
    }
    pub fn native_contextual_message(&self) -> String {
        let Some(context) = &self.0.context else {
            return self.native_message();
        };
        struct Raw<'a>(&'a Source);
        impl fmt::Display for Raw<'_> {
            fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self.0 {
                    Source::Static(text) => output.write_str(text),
                    Source::Text(text) => output.write_str(text.as_str()),
                    Source::Os(error) => fmt::Display::fmt(error, output),
                }
            }
        }
        format!("{} {}", context.as_str(), Raw(&self.0.source))
    }
    pub fn belongs_to(&self, budget: &Arc<ContentBudget>) -> bool {
        self.0
            .storage
            .get()
            .is_some_and(|storage| Arc::ptr_eq(storage.budget(), budget))
    }
}
impl fmt::Debug for Diagnostic {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Diagnostic")
            .field("retained_bytes", &self.retained_allocation_bytes())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_original_source_and_context_bind_once_under_real_full_ledger() {
        let text = String::from("original native body");
        let pointer = text.as_ptr();
        let context = DiagnosticContext::prepare("actual-child", None).unwrap();
        let text = PaidDiagnosticText::take_native(text, None).unwrap();
        let source = PreparedDiagnostic::prepare(None)
            .unwrap()
            .with_context(context.clone())
            .unwrap_or_else(|_| panic!("native context"))
            .text_error(text)
            .unwrap_or_else(|_| panic!("native body"));
        let old_reader = source.clone();
        let budget = ContentBudget::new(16, 8192);
        let space = ContentWorkspace::reserve_with_items(
            &budget,
            3,
            source.retained_allocation_bytes() + context.allocation_bytes(),
        )
        .unwrap();
        let before = budget.snapshot();
        let pressure = budget
            .try_reserve(
                before.max_items - before.items,
                before.max_bytes - before.bytes,
            )
            .unwrap();
        old_reader.admit_native_in(&space, &budget).unwrap();
        assert_eq!(old_reader.text().unwrap().as_ptr(), pointer);
        assert!(old_reader.same_source(&source) && source.belongs_to(&budget));
        let foreign_budget = ContentBudget::new(16, 8192);
        let foreign = ContentWorkspace::reserve(&foreign_budget, 4096).unwrap();
        let a = budget.snapshot();
        let b = foreign_budget.snapshot();
        assert!(
            old_reader.admit_native_in(&foreign, &budget).is_err(),
            "foreign workspace cannot use a sufficient old source"
        );
        assert_eq!(budget.snapshot().bytes, a.bytes);
        assert_eq!(foreign_budget.snapshot().bytes, b.bytes);
        drop((pressure, source, context, space, foreign));
        assert_eq!(foreign_budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 3);
        drop(old_reader);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }

    #[test]
    fn failed_legacy_admission_preserves_original_body_for_actual_retry() {
        let text = String::from("native input is not discarded");
        let pointer = text.as_ptr();
        let source = PreparedDiagnostic::prepare(None)
            .unwrap()
            .text_error(PaidDiagnosticText::take_native(text, None).unwrap())
            .unwrap_or_else(|_| panic!("native body"));
        let budget = ContentBudget::new(8, 4096);
        let space = ContentWorkspace::reserve(&budget, 0).unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items, state.max_bytes - state.bytes)
            .unwrap();
        assert!(source.admit_native_in(&space, &budget).is_err());
        assert_eq!(source.text().unwrap().as_ptr(), pointer);
        assert!(!source.belongs_to(&budget));
        drop(pressure);
        source.admit_native_in(&space, &budget).unwrap();
        assert_eq!(source.text().unwrap().as_ptr(), pointer);
        drop((space, source));
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }

    #[test]
    fn original_dynamic_allocation_and_last_shared_reader_keep_the_same_credit() {
        let budget = ContentBudget::new(16, 4096);
        let text = String::from("controlled original diagnostic");
        let original = text.as_ptr();
        let text = PaidDiagnosticText::take_native(text, Some(&budget)).unwrap();
        assert_eq!(text.as_str().as_ptr(), original);
        let prepared = PreparedDiagnostic::prepare(Some(&budget)).unwrap();
        let diagnostic = prepared
            .text_error(text)
            .unwrap_or_else(|_| panic!("same source ledger"));
        assert_eq!(diagnostic.text().unwrap().as_ptr(), original);
        let watcher = diagnostic.clone();
        drop(diagnostic);
        assert!(budget.snapshot().items > 0 && budget.snapshot().bytes > 0);
        assert_eq!(watcher.text(), Some("controlled original diagnostic"));
        drop(watcher);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }

    #[test]
    fn foreign_context_is_rejected_before_a_shared_node_can_be_constructed() {
        let a = ContentBudget::new(16, 4096);
        let b = ContentBudget::new(16, 4096);
        let prepared = PreparedDiagnostic::prepare(Some(&a)).unwrap();
        let foreign = DiagnosticContext::prepare("actual child", Some(&b)).unwrap();
        let returned = prepared.with_context(foreign);
        assert!(returned.is_err());
        drop(returned);
        assert_eq!((a.snapshot().bytes, b.snapshot().bytes), (0, 0));
    }

    #[test]
    fn custom_io_payload_is_not_misrepresented_as_a_paid_os_code() {
        let budget = ContentBudget::new(16, 4096);
        let prepared = PreparedDiagnostic::prepare(Some(&budget)).unwrap();
        // This externally supplied native Custom really owns arbitrary text.
        // The connected constructor must return it, rather than hide that body.
        let error = io::Error::other("externally supplied opaque native payload");
        let returned = prepared.os_error(error);
        assert!(returned.is_err());
        let (_, error) = returned.err().unwrap();
        assert!(error.get_ref().is_some());
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn no_credit_rejects_before_source_construction_and_debug_never_formats_body() {
        let empty = ContentBudget::new(0, 0);
        assert!(PreparedDiagnostic::prepare(Some(&empty)).is_err());
        let budget = ContentBudget::new(16, 4096);
        let context = DiagnosticContext::prepare("child-id", Some(&budget)).unwrap();
        let prepared = PreparedDiagnostic::prepare(Some(&budget))
            .unwrap()
            .with_context(context)
            .unwrap_or_else(|_| panic!("same ledger"));
        let diagnostic = prepared.static_error("SYNTHETIC_PRIVATE_DIAGNOSTIC");
        let owned = crate::OwnedSubagentError::Runtime(diagnostic.clone());
        assert!(!format!("{owned:?}").contains("SYNTHETIC_PRIVATE"));
        assert!(!owned.to_string().contains("SYNTHETIC_PRIVATE"));
        assert_eq!(
            owned.into_native(),
            crate::SubagentError::Runtime("child-id SYNTHETIC_PRIVATE_DIAGNOSTIC".into())
        );
        assert!(budget.snapshot().bytes > 0);
        drop(diagnostic);
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[test]
    fn exhausted_native_handoff_returns_the_same_original_string_for_retry() {
        let empty = ContentBudget::new(0, 0);
        let text = String::from("original diagnostic to retain");
        let original = text.as_ptr();
        let (_, returned) = PaidDiagnosticText::take_native(text, Some(&empty))
            .err()
            .unwrap();
        assert_eq!(returned.as_ptr(), original);
        assert_eq!(returned, "original diagnostic to retain");
    }

    #[test]
    fn same_text_from_two_original_errors_is_not_the_same_source() {
        let budget = ContentBudget::new(16, 4096);
        let first = PreparedDiagnostic::prepare(Some(&budget))
            .unwrap()
            .static_error("same actual message");
        let second = PreparedDiagnostic::prepare(Some(&budget))
            .unwrap()
            .static_error("same actual message");
        assert!(!first.same_source(&second));
        assert!(first.same_source(&first.clone()));
        drop((first, second));
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
