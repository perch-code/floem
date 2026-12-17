use std::sync::atomic::AtomicU64;

use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use crate::{
    effect::observer_clean_up,
    runtime::{RUNTIME, Runtime},
    signal::SignalState,
    sync_runtime::SYNC_RUNTIME,
};

/// An internal id which can reference a Signal/Effect/Scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(u64);

/// Compact set of `Id`s that stores up to 3 entries inline without heap allocation
/// and spills to a boxed `FxHashSet<Id>` at 4 or more entries.
#[derive(Debug, Clone)]
pub enum IdSet {
    Inline { len: u8, items: [Id; 3] },
    Heap(Box<FxHashSet<Id>>),
}

impl Default for IdSet {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            len: 0,
            items: [Id(0); 3],
        }
    }
}

impl IdSet {
    #[inline]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Inline { len, .. } => *len == 0,
            Self::Heap(set) => set.is_empty(),
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len as usize,
            Self::Heap(set) => set.len(),
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn contains(&self, id: &Id) -> bool {
        match self {
            Self::Inline { len, items } => items[..*len as usize].contains(id),
            Self::Heap(set) => set.contains(id),
        }
    }

    #[inline]
    pub fn insert(&mut self, id: Id) -> bool {
        match self {
            Self::Inline { len, items } => {
                let n = *len as usize;
                if items[..n].contains(&id) {
                    return false;
                }
                if n < 3 {
                    items[n] = id;
                    *len = (n + 1) as u8;
                    return true;
                }
                let mut set = FxHashSet::with_capacity_and_hasher(4, Default::default());
                for item in items.iter().copied() {
                    set.insert(item);
                }
                set.insert(id);
                *self = Self::Heap(Box::new(set));
                true
            }
            Self::Heap(set) => set.insert(id),
        }
    }

    #[inline]
    pub fn remove(&mut self, id: &Id) -> bool {
        match self {
            Self::Inline { len, items } => {
                let n = *len as usize;
                if let Some(pos) = items[..n].iter().position(|x| x == id) {
                    items[pos] = items[n - 1];
                    *len = (n - 1) as u8;
                    true
                } else {
                    false
                }
            }
            Self::Heap(set) => {
                let removed = set.remove(id);
                if set.is_empty() {
                    *self = Self::default();
                }
                removed
            }
        }
    }

    #[inline]
    pub fn to_smallvec(&self) -> SmallVec<[Id; 4]> {
        match self {
            Self::Inline { len, items } => SmallVec::from_slice(&items[..*len as usize]),
            Self::Heap(set) => set.iter().copied().collect(),
        }
    }
}

pub enum IdSetIntoIter {
    Inline { items: [Id; 3], idx: u8, len: u8 },
    Heap(std::collections::hash_set::IntoIter<Id>),
}

impl Iterator for IdSetIntoIter {
    type Item = Id;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline { items, idx, len } => {
                if *idx < *len {
                    let item = items[*idx as usize];
                    *idx += 1;
                    Some(item)
                } else {
                    None
                }
            }
            Self::Heap(iter) => iter.next(),
        }
    }
}

impl IntoIterator for IdSet {
    type Item = Id;
    type IntoIter = IdSetIntoIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Inline { len, items } => IdSetIntoIter::Inline { items, idx: 0, len },
            Self::Heap(set) => IdSetIntoIter::Heap((*set).into_iter()),
        }
    }
}

impl Id {
    /// Create a new Id that's next in order
    pub(crate) fn next() -> Id {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        Id(COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// Try to get the Signal that links with this Id
    pub(crate) fn signal(&self) -> Option<SignalState> {
        if Runtime::is_ui_thread() {
            if let Some(sig) = RUNTIME.with(|runtime| runtime.signals.borrow().get(self).cloned()) {
                return Some(sig);
            }
            SYNC_RUNTIME.get_signal(self).map(Into::into)
        } else {
            SYNC_RUNTIME.get_signal(self).map(Into::into)
        }
    }

    /// Try to set the Signal to be linking with this Id
    pub(crate) fn add_signal(&self, signal: SignalState) {
        RUNTIME.with(|runtime| runtime.signals.borrow_mut().insert(*self, signal));
    }

    /// Make this Id a child of the current Scope
    pub(crate) fn set_scope(&self) {
        RUNTIME.with(|runtime| {
            let scope = *runtime.current_scope.borrow();
            runtime
                .children
                .borrow_mut()
                .entry(scope)
                .or_default()
                .insert(*self);
            runtime.parents.borrow_mut().insert(*self, scope);
        });
    }

    /// Dispose only the children of this Id without removing resources tied to the Id itself.
    pub(crate) fn dispose_children(&self) {
        if let Ok(Some(children)) =
            RUNTIME.try_with(|runtime| runtime.children.borrow_mut().remove(self))
        {
            for child in children {
                child.dispose();
            }
        }
    }

    /// Dispose the relevant resources that's linking to this Id, and the all the children
    /// and grandchildren.
    pub(crate) fn dispose(&self) {
        self.dispose_inner(true);
    }

    fn dispose_inner(&self, detach_from_parent: bool) {
        if !Runtime::is_ui_thread() {
            // Bounce disposal work to the UI thread so we clean up the correct runtime.
            SYNC_RUNTIME.enqueue_disposals([*self]);
            return;
        }

        if let Ok((children, signal, effect)) = RUNTIME.try_with(|runtime| {
            // Clean up scope-specific data
            runtime.scope_contexts.borrow_mut().remove(self);
            if let Some(parent) = runtime.parents.borrow_mut().remove(self)
                && detach_from_parent
            {
                let mut children_map = runtime.children.borrow_mut();
                if let Some(siblings) = children_map.get_mut(&parent) {
                    siblings.remove(self);
                    if siblings.is_empty() {
                        children_map.remove(&parent);
                    }
                }
            }

            (
                runtime.children.borrow_mut().remove(self),
                runtime.signals.borrow_mut().remove(self),
                runtime.effects.borrow_mut().remove(self),
            )
        }) {
            if let Some(children) = children {
                for child in children {
                    child.dispose_inner(false);
                }
            }

            if let Some(effect) = effect {
                observer_clean_up(&effect);
            }

            let mut signal = signal;
            if signal.is_none() {
                signal = SYNC_RUNTIME.remove_signal(self).map(Into::into);
            }
            Self::cleanup_signal(signal);
        } else if let Some(signal) = SYNC_RUNTIME.remove_signal(self) {
            Self::cleanup_signal(Some(signal.into()));
        }
    }

    fn cleanup_signal(signal: Option<SignalState>) {
        if let Some(signal) = signal {
            for effect_id in signal.subscriber_ids() {
                // Drop any effect that was subscribed to this signal so it can't linger
                // with dangling dependencies.
                effect_id.dispose();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use crate::{
        SignalTrack, SignalUpdate, create_effect, create_rw_signal,
        runtime::{RUNTIME, Runtime},
        scope::Scope,
    };

    #[test]
    fn effect_disposed_when_dependency_signal_disposed() {
        let parent = Scope::new();
        let signal_scope = parent.create_child();
        let (signal, setter) = signal_scope.create_signal(0);

        let count = Rc::new(Cell::new(0));
        parent.enter(|| {
            let count = count.clone();
            create_effect(move |_| {
                signal.track();
                count.set(count.get() + 1);
            });
        });

        assert_eq!(count.get(), 1);

        // Disposing the signal's scope should clean up the subscribing effect.
        signal_scope.dispose();

        // Mutations after disposal should not rerun the effect.
        setter.set(1);
        Runtime::drain_pending_work();
        assert_eq!(count.get(), 1);

        // The effect should be removed from the runtime.
        RUNTIME.with(|runtime| assert!(runtime.effects.borrow().is_empty()));
    }

    #[test]
    fn signals_created_by_effect_are_disposed_with_effect() {
        let parent = Scope::new();
        let dep_scope = parent.create_child();
        let (dep_signal, dep_setter) = dep_scope.create_signal(0);

        let created_signal = Rc::new(std::cell::RefCell::new(None));
        let run_count = Rc::new(Cell::new(0));

        parent.enter(|| {
            let created_signal = created_signal.clone();
            let run_count = run_count.clone();
            create_effect(move |_| {
                dep_signal.track();
                run_count.set(run_count.get() + 1);
                if created_signal.borrow().is_none() {
                    created_signal.replace(Some(create_rw_signal(0)));
                }
            });
        });

        assert_eq!(run_count.get(), 1);
        let inner_signal = created_signal.borrow().expect("signal created");
        assert!(inner_signal.id().signal().is_some());

        // Dispose the dependency scope; the effect should be disposed and clean up its children.
        dep_scope.dispose();
        Runtime::drain_pending_work();

        // Mutating the dependency after disposal should do nothing.
        dep_setter.set(1);
        Runtime::drain_pending_work();
        assert_eq!(run_count.get(), 1);

        assert!(inner_signal.id().signal().is_none());
        RUNTIME.with(|runtime| assert!(runtime.effects.borrow().is_empty()));
    }

    #[test]
    fn disposing_scope_drops_signals_and_effects() {
        let scope = Scope::new();
        let (signal, setter) = scope.create_signal(0);
        let signal_id = signal.id();

        let run_count = Rc::new(Cell::new(0));
        scope.enter(|| {
            let run_count = run_count.clone();
            create_effect(move |_| {
                signal.track();
                run_count.set(run_count.get() + 1);
            });
        });

        // Sanity: effect ran and runtime holds signal/effect.
        assert_eq!(run_count.get(), 1);
        RUNTIME.with(|runtime| {
            assert!(runtime.signals.borrow().contains_key(&signal_id));
            assert_eq!(runtime.effects.borrow().len(), 1);
            assert!(runtime.children.borrow().get(&scope.0).is_some());
        });

        // Dispose the scope; both signal and effect should be cleaned up.
        scope.dispose();
        Runtime::drain_pending_work();

        setter.set(1);
        Runtime::drain_pending_work();
        assert_eq!(run_count.get(), 1);

        RUNTIME.with(|runtime| {
            assert!(runtime.signals.borrow().get(&signal_id).is_none());
            assert!(runtime.effects.borrow().is_empty());
            assert!(runtime.children.borrow().get(&scope.0).is_none());
        });
    }

    #[test]
    fn set_parent_reparents_scope() {
        // Create two independent scopes (simulating eager construction)
        let parent = Scope::new();
        let child = Scope::new();

        // Initially child has no parent
        assert!(child.parent().is_none());

        // Re-parent child under parent
        child.set_parent(parent);

        // Verify parent relationship
        assert_eq!(child.parent().map(|s| s.0), Some(parent.0));

        // Verify child is in parent's children set
        RUNTIME.with(|runtime| {
            let children = runtime.children.borrow();
            let parent_children = children
                .get(&parent.0)
                .expect("parent should have children");
            assert!(parent_children.contains(&child.0));
        });
    }

    #[test]
    fn set_parent_disposes_with_new_parent() {
        let parent = Scope::new();
        let child = Scope::new();

        // Create a signal in the child scope
        let signal = child.create_rw_signal(42);
        let signal_id = signal.id();

        // Re-parent child under parent
        child.set_parent(parent);

        // Signal should still exist
        assert!(signal_id.signal().is_some());

        // Dispose parent - should also dispose child and its signal
        parent.dispose();
        Runtime::drain_pending_work();

        // Signal should be cleaned up
        assert!(signal_id.signal().is_none());
    }

    #[test]
    fn set_parent_removes_from_old_parent() {
        let old_parent = Scope::new();
        let new_parent = Scope::new();
        let child = old_parent.create_child();

        // Verify initial parent
        assert_eq!(child.parent().map(|s| s.0), Some(old_parent.0));

        // Re-parent to new parent
        child.set_parent(new_parent);

        // Verify new parent
        assert_eq!(child.parent().map(|s| s.0), Some(new_parent.0));

        // Verify removed from old parent's children
        RUNTIME.with(|runtime| {
            let children = runtime.children.borrow();
            if let Some(old_children) = children.get(&old_parent.0) {
                assert!(!old_children.contains(&child.0));
            }
        });

        // Verify added to new parent's children
        RUNTIME.with(|runtime| {
            let children = runtime.children.borrow();
            let new_children = children
                .get(&new_parent.0)
                .expect("new parent should have children");
            assert!(new_children.contains(&child.0));
        });
    }
}
