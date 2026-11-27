//! Paid internal subagent failures. The public native error enum stays intact.

use std::fmt;
use std::sync::{Arc, OnceLock};

use protocol::{BudgetExceeded, ContentBudget, ContentReservation};

use crate::{Diagnostic, SubagentError};

struct Group {
    errors: Vec<OwnedSubagentError>,
    storage: OnceLock<ContentReservation>,
}

/// Opaque native source: the original public error remains intact. Its source
/// allocation can be admitted once at the real connected handoff, without a
/// diagnostic body copy or a change to SubagentError's public variants.
pub struct NativeSubagentError {
    pub(crate) error: SubagentError,
    storage: OnceLock<ContentReservation>,
}
impl NativeSubagentError {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>()
            + match &self.error {
                SubagentError::Runtime(text)
                | SubagentError::Persistence(text)
                | SubagentError::InvalidArguments(text) => text.capacity(),
                _ => 0,
            }
    }
    fn items(&self) -> usize {
        1 + usize::from(
            matches!(&self.error, SubagentError::Runtime(text) | SubagentError::Persistence(text) | SubagentError::InvalidArguments(text) if text.capacity() != 0),
        )
    }
    fn validate(&self, budget: &Arc<ContentBudget>) -> Result<(), BudgetExceeded> {
        if self
            .storage
            .get()
            .is_some_and(|guard| !Arc::ptr_eq(guard.budget(), budget))
        {
            return Err(foreign(budget, self.bytes()));
        }
        Ok(())
    }
}
fn foreign(budget: &Arc<ContentBudget>, bytes: usize) -> BudgetExceeded {
    let state = budget.snapshot();
    BudgetExceeded {
        requested_items: 1,
        requested_bytes: bytes,
        items: state.items,
        bytes: state.bytes,
        max_items: state.max_items,
        max_bytes: state.max_bytes,
    }
}
fn attach(
    slot: &OnceLock<ContentReservation>,
    space: &Arc<protocol::ContentWorkspace>,
    budget: &Arc<ContentBudget>,
    items: usize,
    bytes: usize,
) -> Result<(), BudgetExceeded> {
    if !space.belongs_to(budget) {
        return Err(foreign(budget, bytes));
    }
    if let Some(guard) = slot.get() {
        return if Arc::ptr_eq(guard.budget(), budget) {
            Ok(())
        } else {
            Err(foreign(budget, bytes))
        };
    }
    let extra = space.prepare_capacity(items, bytes)?;
    space.supply(extra);
    if let Err(guard) = slot.set(space.take(items, bytes)?.into_storage()) {
        drop(guard);
        if !Arc::ptr_eq(
            slot.get().expect("the winning actual owner").budget(),
            budget,
        ) {
            return Err(foreign(budget, bytes));
        }
    }
    Ok(())
}

/// Actual connected callers retain this value through output conversion.
/// Default/native implementations retain their original public error semantics.
#[derive(Clone)]
pub enum OwnedSubagentError {
    Native(Arc<NativeSubagentError>),
    /// Unit native errors have no independent source allocation.
    Known(KnownSubagentError),
    StaticRuntime(&'static str),
    StaticInvalidArguments(&'static str),
    ContextualNative(crate::DiagnosticContext, Arc<NativeSubagentError>),
    Unconfirmed(crate::DiagnosticContext),
    Runtime(Diagnostic),
    Persistence(Diagnostic),
    Quota(BudgetExceeded),
    Aggregate(OwnedSubagentErrors),
}
#[derive(Clone, Copy, Debug)]
pub enum KnownSubagentError {
    NotFound,
    NotResumable,
    CapacityExceeded,
    Cancelled,
    ShuttingDown,
}
impl KnownSubagentError {
    fn native(self) -> SubagentError {
        match self {
            Self::NotFound => SubagentError::NotFound,
            Self::NotResumable => SubagentError::NotResumable(String::new()),
            Self::CapacityExceeded => SubagentError::CapacityExceeded,
            Self::Cancelled => SubagentError::Cancelled,
            Self::ShuttingDown => SubagentError::ShuttingDown,
        }
    }
}
#[derive(Clone)]
pub struct OwnedSubagentErrors(Arc<Group>);

pub type OwnedSubagentResult<T> = Result<T, OwnedSubagentError>;

impl OwnedSubagentError {
    /// Compatibility boundary for a native/third-party implementation.
    pub fn from_native(error: SubagentError) -> Self {
        let known = match error {
            SubagentError::NotFound => KnownSubagentError::NotFound,
            SubagentError::NotResumable(reason) if reason.is_empty() => {
                KnownSubagentError::NotResumable
            }
            SubagentError::CapacityExceeded => KnownSubagentError::CapacityExceeded,
            SubagentError::Cancelled => KnownSubagentError::Cancelled,
            SubagentError::ShuttingDown => KnownSubagentError::ShuttingDown,
            error => {
                return Self::Native(Arc::new(NativeSubagentError {
                    error,
                    storage: OnceLock::new(),
                }))
            }
        };
        Self::Known(known)
    }

    /// Prepare the actual shared entry array before cloning its Arc references.
    /// There is no joined internal diagnostic String.
    pub fn aggregate(
        errors: &[Self],
        budget: Option<&Arc<ContentBudget>>,
    ) -> Result<Self, BudgetExceeded> {
        let bytes = std::mem::size_of::<Group>()
            + 2 * std::mem::size_of::<usize>()
            + errors.len().saturating_mul(std::mem::size_of::<Self>());
        let storage = budget
            .map(|budget| budget.try_reserve(1, bytes))
            .transpose()?;
        Ok(Self::Aggregate(OwnedSubagentErrors(Arc::new(Group {
            errors: errors.to_vec(),
            storage: storage
                .map(protocol::ContentReservation::into_storage)
                .map_or_else(OnceLock::new, OnceLock::from),
        }))))
    }

    /// Only a public/native caller may request this independent String copy.
    /// Connected callers use the paid value and its redacted Display instead.
    pub fn into_native(self) -> SubagentError {
        match self {
            Self::Unconfirmed(context) => SubagentError::Runtime(context.as_str().to_owned()),
            Self::ContextualNative(context, error) => {
                let message = match &error.error {
                    SubagentError::Runtime(message)
                    | SubagentError::Persistence(message)
                    | SubagentError::InvalidArguments(message) => message.as_str(),
                    _ => {
                        return Arc::try_unwrap(error)
                            .map(|source| source.error)
                            .unwrap_or_else(|source| source.error.clone())
                    }
                };
                SubagentError::Runtime(format!("{} {}", context.as_str(), message))
            }
            Self::Known(error) => error.native(),
            Self::StaticRuntime(message) => SubagentError::Runtime(message.into()),
            Self::StaticInvalidArguments(message) => {
                SubagentError::InvalidArguments(message.into())
            }
            Self::Native(error) => Arc::try_unwrap(error)
                .map(|source| source.error)
                .unwrap_or_else(|source| source.error.clone()),
            Self::Runtime(error) => SubagentError::Runtime(error.native_contextual_message()),
            Self::Persistence(error) => {
                SubagentError::Persistence(error.native_contextual_message())
            }
            Self::Quota(_) => {
                SubagentError::Runtime("cleanup diagnostic content budget exhausted".into())
            }
            Self::Aggregate(errors) => {
                let mut output = String::new();
                for error in &errors.0.errors {
                    if !output.is_empty() {
                        output.push(' ');
                    }
                    match error.clone().into_native() {
                        SubagentError::Runtime(text)
                        | SubagentError::Persistence(text)
                        | SubagentError::InvalidArguments(text) => output.push_str(&text),
                        error => output.push_str(&error.to_string()),
                    }
                }
                SubagentError::Runtime(output)
            }
        }
    }

    pub fn validate_budget(&self, budget: &Arc<ContentBudget>) -> Result<(), BudgetExceeded> {
        match self {
            Self::Runtime(error) | Self::Persistence(error) => error.validate_budget(budget),
            Self::Native(error) => error.validate(budget),
            Self::ContextualNative(context, error) => {
                context.validate_budget(budget)?;
                error.validate(budget)
            }
            Self::Unconfirmed(context) => context.validate_budget(budget),
            Self::Aggregate(group) => {
                if group
                    .0
                    .storage
                    .get()
                    .is_some_and(|guard| !Arc::ptr_eq(guard.budget(), budget))
                {
                    return Err(foreign(budget, 0));
                }
                for error in &group.0.errors {
                    error.validate_budget(budget)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    /// Admission binds the same actual legacy source before it enters a
    /// connected cache, result or retry. No original payload is discarded on
    /// quota failure; all successfully attached credits stay with their owner.
    pub fn admit_native_in(
        &self,
        space: &Arc<protocol::ContentWorkspace>,
        budget: &Arc<ContentBudget>,
    ) -> Result<(), BudgetExceeded> {
        self.validate_budget(budget)?;
        match self {
            Self::Runtime(error) | Self::Persistence(error) => error.admit_native_in(space, budget),
            Self::Native(error) => {
                attach(&error.storage, space, budget, error.items(), error.bytes())
            }
            Self::ContextualNative(context, error) => {
                context.admit_native_in(space, budget)?;
                attach(&error.storage, space, budget, error.items(), error.bytes())
            }
            Self::Unconfirmed(context) => context.admit_native_in(space, budget),
            Self::Aggregate(group) => {
                let bytes = std::mem::size_of::<Group>()
                    + 2 * std::mem::size_of::<usize>()
                    + group.0.errors.capacity() * std::mem::size_of::<Self>();
                attach(&group.0.storage, space, budget, 1, bytes)?;
                for error in &group.0.errors {
                    error.admit_native_in(space, budget)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Preserve an actual child association without cloning a legacy body.
    /// Only the explicit native projection formats context and body together.
    pub fn with_context(self, context: crate::DiagnosticContext) -> Self {
        match self {
            Self::Native(error) => Self::ContextualNative(context, error),
            error => error,
        }
    }

    pub fn visit_diagnostics(&self, visit: &mut impl FnMut(&Diagnostic)) {
        match self {
            Self::Runtime(error) | Self::Persistence(error) => visit(error),
            Self::Aggregate(errors) => {
                for error in &errors.0.errors {
                    error.visit_diagnostics(visit);
                }
            }
            _ => {}
        }
    }

    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        match self {
            Self::Runtime(error) | Self::Persistence(error) => Some(error),
            _ => None,
        }
    }
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Known(KnownSubagentError::Cancelled))
            || matches!(self, Self::Native(error) if matches!(error.error, SubagentError::Cancelled))
    }
    pub fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Runtime(a), Self::Runtime(b)) | (Self::Persistence(a), Self::Persistence(b)) => {
                a.same_source(b)
            }
            (Self::Native(a), Self::Native(b))
            | (Self::ContextualNative(_, a), Self::ContextualNative(_, b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
impl From<SubagentError> for OwnedSubagentError {
    fn from(error: SubagentError) -> Self {
        Self::from_native(error)
    }
}
impl fmt::Display for OwnedSubagentError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(error) => fmt::Display::fmt(&error.native(), output),
            Self::StaticInvalidArguments(_) => output.write_str("invalid subagent arguments"),
            Self::StaticRuntime(_) | Self::ContextualNative(_, _) | Self::Unconfirmed(_) => {
                output.write_str("subagent runtime failed")
            }
            Self::Native(error) => match &error.error {
                SubagentError::InvalidArguments(_) => {
                    output.write_str("invalid subagent arguments")
                }
                _ => fmt::Display::fmt(&error.error, output),
            },
            Self::Persistence(_) => output.write_str("subagent persistence failed"),
            Self::Runtime(_) | Self::Aggregate(_) => output.write_str("subagent runtime failed"),
            Self::Quota(_) => output.write_str("cleanup diagnostic content budget exhausted"),
        }
    }
}
impl fmt::Debug for OwnedSubagentError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Known(_) => "known",
            Self::StaticInvalidArguments(_) => "invalid_arguments",
            Self::StaticRuntime(_) | Self::ContextualNative(_, _) | Self::Unconfirmed(_) => {
                "runtime"
            }
            Self::Native(error) => match &error.error {
                SubagentError::InvalidArguments(_) => "invalid_arguments",
                SubagentError::NotFound => "not_found",
                SubagentError::NotResumable(_) => "not_resumable",
                SubagentError::NameConflict(_) => "name_conflict",
                SubagentError::CapacityExceeded => "capacity",
                SubagentError::ResultTooLarge(_) => "result_too_large",
                SubagentError::Cancelled => "cancelled",
                SubagentError::ShuttingDown => "shutting_down",
                SubagentError::Persistence(_) => "persistence",
                SubagentError::Runtime(_) => "runtime",
            },
            Self::Runtime(_) => "runtime",
            Self::Persistence(_) => "persistence",
            Self::Quota(_) => "quota",
            Self::Aggregate(_) => "aggregate",
        };
        output
            .debug_struct("OwnedSubagentError")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    #[test]
    fn original_native_error_and_actual_last_result_keep_their_one_admission() {
        let native = SubagentError::Runtime("PRIVATE_NATIVE_SOURCE".into());
        let original = native.clone();
        let error = OwnedSubagentError::from_native(native);
        let old_result = error.clone();
        let budget = ContentBudget::new(16, 8192);
        let space = protocol::ContentWorkspace::reserve_with_items(&budget, 2, 1024).unwrap();
        old_result.admit_native_in(&space, &budget).unwrap();
        assert!(old_result.same_source(&error));
        let foreign = ContentBudget::new(16, 8192);
        let foreign_space = protocol::ContentWorkspace::reserve(&foreign, 4096).unwrap();
        assert!(old_result.admit_native_in(&foreign_space, &budget).is_err());
        drop((space, error, foreign_space));
        assert!(budget.snapshot().items >= 2 && budget.snapshot().bytes > 0);
        assert!(!old_result.to_string().contains("PRIVATE_NATIVE_SOURCE"));
        assert_eq!(old_result.into_native(), original);
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
        assert_eq!(foreign.snapshot().bytes, 0);
    }
    #[test]
    fn untrusted_native_body_is_not_a_connected_projection() {
        for error in [
            SubagentError::InvalidArguments("SYNTHETIC_PRIVATE_NATIVE".into()),
            SubagentError::Runtime("SYNTHETIC_PRIVATE_NATIVE".into()),
            SubagentError::Persistence("SYNTHETIC_PRIVATE_NATIVE".into()),
        ] {
            let original = error.clone();
            let owned = OwnedSubagentError::from_native(error);
            assert!(!owned.to_string().contains("SYNTHETIC_PRIVATE"));
            assert!(!format!("{owned:?}").contains("SYNTHETIC_PRIVATE"));
            assert_eq!(owned.into_native(), original);
        }
    }
}
