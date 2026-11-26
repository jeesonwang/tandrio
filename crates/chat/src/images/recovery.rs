//! Process-local owner for cleanup failures with a proven pre-append rejection.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use protocol::{ContentBudget, ContentReservation, FittedImage};

use super::{
    directory_identity, open_dir_nofollow, store_locked, SessionImageStore, StagedImage,
    CLEANUP_UNCONFIRMED, UNAVAILABLE,
};

type Link = Option<RecoverySlot>;

static PENDING: Mutex<PendingImages> = Mutex::new(PendingImages {
    images: None,
    observing: None,
    deletion_generation: 0,
});

struct PendingImages {
    images: Link,
    observing: MarkerLink,
    deletion_generation: u64,
}

impl PendingImages {
    fn take_matching(&mut self, matches: impl Fn(&Record) -> bool) -> Link {
        let mut work = None;
        let mut other = None;
        while let Some(slot) = pop(&mut self.images) {
            if matches(slot.record()) {
                push(&mut work, slot);
            } else {
                push(&mut other, slot);
            }
        }
        self.images = other;
        work
    }

    fn take_markers(&mut self, batch: u64) -> MarkerLink {
        let mut selected = None;
        let mut cursor = &mut self.observing;
        while let Some(head) = cursor {
            if head[0].batch == batch {
                let mut marker = cursor.take().expect("active image observation");
                *cursor = marker[0].next.take();
                marker[0].next = selected;
                selected = Some(marker);
            } else {
                cursor = &mut cursor.as_mut().expect("active image observation")[0].next;
            }
        }
        selected
    }
}

struct Record {
    store: Arc<SessionImageStore>,
    image: StagedImage,
}

struct Node {
    next: Link,
    record: Option<Record>,
    funding: Option<ContentReservation>,
    marker: MarkerLink,
    observed_unlinked: bool,
}

type MarkerLink = Option<Box<[ObservationMarker; 1]>>;

struct ObservationMarker {
    next: MarkerLink,
    store: Option<Arc<SessionImageStore>>,
    batch: u64,
}

pub(super) struct ActiveImages {
    budget: Arc<ContentBudget>,
    images: Link,
}

impl ActiveImages {
    pub(super) fn new(budget: Arc<ContentBudget>) -> Self {
        Self {
            budget,
            images: None,
        }
    }

    pub(super) fn store(
        &mut self,
        store: &Arc<SessionImageStore>,
        image: &FittedImage,
    ) -> Result<(std::path::PathBuf, String), &'static str> {
        let dir = store.dir.lock().unwrap_or_else(|error| error.into_inner());
        let ext = protocol::extension_for_mime(image.mime).ok_or(UNAVAILABLE)?;
        // UUID text, longest temporary or final extension, and NUL.
        let mut slot = Some(RecoverySlot::reserve(
            &self.budget,
            store,
            36 + ext.len().max(4) + 1,
        )?);
        let result = store_locked(
            &dir,
            &store.path,
            Some(&store.pending_path),
            image,
            |image| {
                let slot = slot.take().expect("funded image recovery slot");
                slot.with_image(Arc::clone(store), image).retain();
            },
        );
        match result {
            Ok((path, image)) => {
                let final_name = image.name.to_str().map(str::to_string).unwrap_or_default();
                let slot = slot.expect("funded image recovery slot");
                push(&mut self.images, slot.with_image(Arc::clone(store), image));
                Ok((path, final_name))
            }
            Err(error) => {
                if let Some(slot) = slot {
                    slot.retire();
                }
                Err(error)
            }
        }
    }

    pub(super) fn disarm(&mut self) {
        while let Some(slot) = pop(&mut self.images) {
            slot.retire();
        }
    }

    pub(super) fn reclaim(&mut self) -> (Result<(), &'static str>, Vec<String>) {
        let mut result = Ok(());
        let mut removed = Vec::new();
        while let Some(slot) = pop(&mut self.images) {
            let record = slot.record();
            if record.store.remove_staged(&record.image).is_ok() {
                if let Ok(name) = record.image.name.to_str() {
                    removed.push(name.to_string());
                }
                slot.retire();
            } else if slot.retain() {
                result = Err(CLEANUP_UNCONFIRMED);
            }
        }
        (result, removed)
    }
}

/// A funded failure record allocated before creating the file. Publishing it
/// to the owner only links already-allocated memory.
struct RecoverySlot(Box<[Node; 1]>);

impl RecoverySlot {
    fn reserve(
        budget: &Arc<ContentBudget>,
        store: &SessionImageStore,
        max_name_bytes: usize,
    ) -> Result<Self, &'static str> {
        // Conservatively include the whole store and ledger if this record is
        // the only surviving owner of either Arc. Generated names have a
        // fixed upper bound and CString stores the terminating byte.
        let bytes = std::mem::size_of::<Node>()
            .saturating_add(std::mem::size_of::<ObservationMarker>())
            .saturating_add(max_name_bytes)
            .saturating_add(std::mem::size_of::<SessionImageStore>())
            .saturating_add(store.path.capacity())
            .saturating_add(std::mem::size_of::<ContentBudget>())
            .saturating_add(4 * std::mem::size_of::<usize>())
            .saturating_add(
                store
                    .writer
                    .as_ref()
                    .map_or(0, |writer| writer.retained_bytes),
            );
        let funding = budget
            .try_reserve(0, bytes)
            .map_err(|_| "content budget exceeded")?
            .into_storage();
        let marker = allocate_slot(ObservationMarker {
            next: None,
            store: None,
            batch: 0,
        })?;
        Ok(Self(allocate_slot(Node {
            next: None,
            record: None,
            funding: Some(funding),
            marker: Some(marker),
            observed_unlinked: false,
        })?))
    }

    fn with_image(mut self, store: Arc<SessionImageStore>, image: StagedImage) -> Self {
        self.0[0].record = Some(Record { store, image });
        self
    }

    fn record(&self) -> &Record {
        self.0[0].record.as_ref().expect("owned image cleanup")
    }

    /// Return whether this record still needs cleanup after the handoff.
    fn retain(self) -> bool {
        self.retain_after_check(|image| image.file.metadata().map(|meta| meta.nlink() == 0))
    }

    fn retain_after_check(
        self,
        mut unlinked: impl FnMut(&StagedImage) -> io::Result<bool>,
    ) -> bool {
        loop {
            let generation = PENDING
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .deletion_generation;
            if matches!(unlinked(&self.record().image), Ok(true)) {
                self.retire();
                return false;
            }
            let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
            // A delete can finish after the link-count check and before
            // publishing this node. Observe the new state before retaining it.
            if generation == pending.deletion_generation {
                push(&mut pending.images, self);
                return true;
            }
        }
    }

    fn retire(mut self) {
        let funding = self.0[0].funding.take();
        drop(self);
        drop(funding);
    }
}

fn allocate_slot<T>(value: T) -> Result<Box<[T; 1]>, &'static str> {
    let mut data = Vec::new();
    data.try_reserve_exact(1)
        .map_err(|_| "image cleanup tracking unavailable")?;
    data.push(value);
    Ok(data
        .into_boxed_slice()
        .try_into()
        .unwrap_or_else(|_| unreachable!("one recovery record allocated")))
}

fn push(link: &mut Link, mut slot: RecoverySlot) {
    slot.0[0].next = link.take();
    *link = Some(slot);
}

fn pop(link: &mut Link) -> Link {
    let mut slot = link.take()?;
    *link = slot.0[0].next.take();
    Some(slot)
}

/// Called under the session writer lease. Detach just this session's failed
/// records so that other admissions never wait for filesystem operations.
pub(super) fn retry_for_dir(dir: &Path) -> io::Result<()> {
    {
        let pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        if pending.images.is_none() && pending.observing.is_none() {
            return Ok(());
        }
    }
    let identity = open_dir_nofollow(dir)
        .and_then(|file| directory_identity(&file))
        .ok();
    let work = {
        let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        let matches =
            |store: &SessionImageStore| store.path == dir || identity == Some(store.identity);
        let mut observing = &pending.observing;
        while let Some(marker) = observing {
            if matches(marker[0].store.as_ref().expect("active image observation")) {
                return Err(io::Error::other(CLEANUP_UNCONFIRMED));
            }
            observing = &marker[0].next;
        }
        pending.take_matching(|record| matches(&record.store))
    };
    retry_images(work, |record| record.store.remove_staged(&record.image))
}

fn retry_images(
    mut work: Link,
    mut remove: impl FnMut(&Record) -> io::Result<()>,
) -> io::Result<()> {
    let mut failed = None;
    while let Some(slot) = pop(&mut work) {
        let record = slot.record();
        if remove(record).is_ok() {
            slot.retire();
        } else {
            push(&mut failed, slot);
        }
    }
    let mut pending = false;
    while let Some(slot) = pop(&mut failed) {
        pending |= slot.retain();
    }
    if pending {
        Err(io::Error::other(CLEANUP_UNCONFIRMED))
    } else {
        Ok(())
    }
}

/// Observe links after ordinary directory deletion. This never unlinks a name
/// or opens a new descriptor, and leaves linked or unreadable records funded.
pub(super) fn settle_deleted_dirs(image_dir: Option<&Path>, child_tree: Option<&Path>) {
    settle_deleted_dirs_with(image_dir, child_tree, || {});
}

fn settle_deleted_dirs_with(
    image_dir: Option<&Path>,
    child_tree: Option<&Path>,
    before_observe: impl FnOnce(),
) {
    let observation = {
        let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        pending.deletion_generation = pending.deletion_generation.wrapping_add(1);
        let batch = pending.deletion_generation;
        let mut work = pending.take_matching(|record| {
            image_dir.is_some_and(|dir| record.store.path == dir)
                || child_tree.is_some_and(|tree| record.store.path.starts_with(tree))
        });
        let mut cursor = &mut work;
        while let Some(slot) = cursor {
            let store = Arc::clone(&slot.record().store);
            let node = &mut slot.0[0];
            let mut marker = node.marker.take().expect("funded image observation");
            marker[0].store = Some(store);
            marker[0].batch = batch;
            marker[0].next = pending.observing.take();
            pending.observing = Some(marker);
            cursor = &mut node.next;
        }
        DeleteObservation { batch, work }
    };
    before_observe();
    observation.settle();
}

// The detached records keep their original descriptors and budget. Their
// prepaid markers remain visible to concurrent loads while metadata is read.
struct DeleteObservation {
    batch: u64,
    work: Link,
}

impl DeleteObservation {
    fn settle(mut self) {
        while self.work.is_some() {
            let generation = PENDING
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .deletion_generation;
            let mut cursor = &mut self.work;
            while let Some(slot) = cursor {
                let node = &mut slot.0[0];
                let record = node.record.as_ref().expect("owned image cleanup");
                node.observed_unlinked =
                    matches!(record.image.file.metadata(), Ok(meta) if meta.nlink() == 0);
                cursor = &mut node.next;
            }
            let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
            if generation == pending.deletion_generation {
                let mut retired = self.finish(&mut pending, true);
                drop(pending);
                while let Some(slot) = pop(&mut retired) {
                    slot.retire();
                }
            }
        }
    }

    fn finish(&mut self, pending: &mut PendingImages, retire_unlinked: bool) -> Link {
        let mut markers = pending.take_markers(self.batch);
        let mut retired = None;
        while let Some(mut slot) = pop(&mut self.work) {
            let mut marker = markers.take().expect("funded image observation");
            markers = marker[0].next.take();
            marker[0].store = None;
            slot.0[0].marker = Some(marker);
            if retire_unlinked && slot.0[0].observed_unlinked {
                push(&mut retired, slot);
            } else {
                push(&mut pending.images, slot);
            }
        }
        retired
    }
}

impl Drop for DeleteObservation {
    fn drop(&mut self) {
        if self.work.is_some() {
            let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
            self.finish(&mut pending, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged_image(
        home: &tempfile::TempDir,
    ) -> (Arc<ContentBudget>, std::path::PathBuf, RecoverySlot) {
        let budget = ContentBudget::new(1, 4096);
        let store = Arc::new(SessionImageStore::open(&home.path().join("session.jsonl")).unwrap());
        let slot = RecoverySlot::reserve(&budget, &store, 41).unwrap();
        let fixture = FittedImage {
            bytes: vec![1],
            mime: "image/png",
            width: 1,
            height: 1,
            decoded_width: 1,
            decoded_height: 1,
        };
        let (_, image) = {
            let dir = store.dir.lock().unwrap();
            store_locked(&dir, &store.path, None, &fixture, |_| {}).unwrap()
        };
        let path = store.path.clone();
        (budget, path, slot.with_image(store, image))
    }

    #[test]
    fn deletion_between_link_check_and_handoff_retires_the_late_transfer() {
        let home = tempfile::tempdir().unwrap();
        let (budget, dir, slot) = staged_image(&home);
        let mut first = true;
        slot.retain_after_check(|image| {
            let unlinked = image.file.metadata()?.nlink() == 0;
            if std::mem::take(&mut first) {
                assert!(!unlinked);
                std::fs::remove_dir_all(&dir).unwrap();
                settle_deleted_dirs(Some(&dir), None);
            }
            Ok(unlinked)
        });
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn an_unreadable_link_count_does_not_release_the_owner() {
        let home = tempfile::tempdir().unwrap();
        let (budget, dir, slot) = staged_image(&home);
        slot.retain_after_check(|_| Err(io::Error::other("injected file metadata failure")));
        assert_ne!(budget.snapshot().bytes, 0);
        std::fs::remove_dir_all(&dir).unwrap();
        settle_deleted_dirs(Some(&dir), None);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn delete_can_observe_the_last_alias_of_a_published_image() {
        let home = tempfile::tempdir().unwrap();
        let (budget, dir, slot) = staged_image(&home);
        let record = slot.record();
        let name = record.image.name.to_str().unwrap();
        let alias = dir.join("last-local-link");
        std::fs::hard_link(dir.join(name), &alias).unwrap();
        assert!(record.store.remove_staged(&record.image).is_err());
        assert_eq!(record.image.file.metadata().unwrap().nlink(), 1);
        assert!(slot.retain());

        std::fs::remove_file(alias).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        settle_deleted_dirs(Some(&dir), None);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn retry_reports_settled_when_last_link_vanishes_after_failed_unlink() {
        let home = tempfile::tempdir().unwrap();
        let (budget, dir, slot) = staged_image(&home);
        let owned_name = slot.record().image.name.to_str().unwrap();
        let last_alias = home.path().join("alias");
        std::fs::hard_link(dir.join(owned_name), &last_alias).unwrap();
        let result = retry_images(Some(slot), |record| {
            let result = record.store.remove_staged(&record.image);
            assert!(result.is_err());
            assert_ne!(budget.snapshot().bytes, 0);
            std::fs::remove_file(&last_alias).unwrap();
            result
        });
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(result.is_ok(), "the held inode was observed without links");
    }

    #[test]
    fn retry_sees_unsettled_owner_while_delete_checks_the_same_inode() {
        let home = tempfile::tempdir().unwrap();
        let (budget, dir, slot) = staged_image(&home);
        let other_home = tempfile::tempdir().unwrap();
        let (other_budget, other_dir, other_slot) = staged_image(&other_home);
        assert!(other_slot.retain());
        let name = slot.record().image.name.to_str().unwrap();
        let outside_link = home.path().join("retained");
        std::fs::hard_link(dir.join(name), &outside_link).unwrap();
        assert!(slot
            .record()
            .store
            .remove_staged(&slot.record().image)
            .is_err());
        assert!(slot.retain());

        let result = std::thread::scope(|threads| {
            let (observing_tx, observing_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let scope = &dir;
            threads.spawn(move || {
                settle_deleted_dirs_with(Some(scope), None, || {
                    observing_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                });
            });
            observing_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let result = retry_for_dir(&dir);
            let other_result = retry_for_dir(&other_dir);
            release_tx.send(()).unwrap();
            assert!(other_result.is_ok());
            assert_eq!(other_budget.snapshot().bytes, 0);
            result
        });
        assert_ne!(budget.snapshot().bytes, 0);
        std::fs::remove_file(outside_link).unwrap();
        retry_for_dir(&dir).unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(
            result.is_err(),
            "an outstanding link must stay visible during settlement"
        );
    }
}
