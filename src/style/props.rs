//! Style property traits, classes, and keys.
//!
//! This module provides the core traits and types for defining and working with
//! style properties:
//! - [`StyleClass`] - trait for defining style classes
//! - [`StyleProp`] - trait for defining style properties
//! - [`StylePropReader`] - trait for reading properties from styles
//! - [`StyleKey`] - unique identifier for style entries
//! - Macros: `style_class!`, `prop!`, `prop_extractor!`

use std::any::{Any, type_name};
use std::fmt::{self, Debug};
use std::hash::{Hash, Hasher};
use std::ptr;
use std::rc::Rc;

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use crate::view::{IntoView, View};
use crate::views::Label;

use super::Style;
use super::selectors::StyleSelectors;
use super::transition::TransitionState;
use super::values::{StyleMapValue, StylePropValue, StyleValue};

// ============================================================================
// StyleClass
// ============================================================================

pub trait StyleClass: Default + Copy + 'static {
    fn key() -> StyleKey;
    fn class_ref() -> StyleClassRef {
        StyleClassRef { key: Self::key() }
    }
}

pub trait StyleDebugGroup: Default + Copy + 'static {
    fn key() -> StyleKey;
    fn group_ref() -> StyleDebugGroupRef {
        StyleDebugGroupRef { key: Self::key() }
    }
    fn member_props() -> Vec<StyleKey>;
    fn debug_view(style: &Style) -> Option<Box<dyn View>>;
}

#[derive(Debug, Clone)]
pub struct StyleClassInfo {
    pub(crate) name: fn() -> &'static str,
}

impl StyleClassInfo {
    pub const fn new<Name>() -> Self {
        StyleClassInfo {
            name: || std::any::type_name::<Name>(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct StyleClassRef {
    pub key: StyleKey,
}

#[derive(Debug, Clone)]
pub struct StyleDebugGroupInfo {
    pub(crate) name: fn() -> &'static str,
    pub(crate) inherited: bool,
    pub(crate) member_props: fn() -> Vec<StyleKey>,
    pub(crate) debug_view: fn(style: &Style) -> Option<Box<dyn View>>,
}

impl StyleDebugGroupInfo {
    pub const fn new<Name>(
        inherited: bool,
        member_props: fn() -> Vec<StyleKey>,
        debug_view: fn(style: &Style) -> Option<Box<dyn View>>,
    ) -> Self {
        StyleDebugGroupInfo {
            name: || std::any::type_name::<Name>(),
            inherited,
            member_props,
            debug_view,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct StyleDebugGroupRef {
    pub key: StyleKey,
}

macro_rules! style_key_selector {
    ($v:vis $name:ident, $sel:expr) => {
        fn $name() -> $crate::style::StyleKey {
            static INFO: $crate::style::StyleKeyInfo = $crate::style::StyleKeyInfo::Selector($sel);
            $crate::style::StyleKey { info: &INFO }
        }
    };
}

pub(crate) use style_key_selector;

#[macro_export]
macro_rules! style_class {
    ($(#[$meta:meta])* $v:vis $name:ident) => {
        $(#[$meta])*
        #[derive(Default, Copy, Clone)]
        $v struct $name;

        impl $crate::style::StyleClass for $name {
            fn key() -> $crate::style::StyleKey {
                static INFO: $crate::style::StyleKeyInfo = $crate::style::StyleKeyInfo::Class(
                    $crate::style::StyleClassInfo::new::<$name>()
                );
                $crate::style::StyleKey { info: &INFO }
            }
        }
    };
}

#[macro_export]
macro_rules! style_debug_group {
    ($(#[$meta:meta])* $v:vis $name:ident $(, inherited = $inherited:ident)?, members = [$($prop:ty),* $(,)?], view = $view:path) => {
        $(#[$meta])*
        #[derive(Default, Copy, Clone)]
        $v struct $name;

        impl $crate::style::StyleDebugGroup for $name {
            fn key() -> $crate::style::StyleKey {
                static INFO: $crate::style::StyleKeyInfo =
                    $crate::style::StyleKeyInfo::DebugGroup(
                        $crate::style::StyleDebugGroupInfo::new::<$name>(
                            style_debug_group!(@inherited $($inherited)?),
                            || vec![$(<$prop as $crate::style::StyleProp>::key()),*],
                            $view,
                        )
                    );
                $crate::style::StyleKey { info: &INFO }
            }

            fn member_props() -> Vec<$crate::style::StyleKey> {
                vec![$(<$prop as $crate::style::StyleProp>::key()),*]
            }

            fn debug_view(style: &$crate::style::Style) -> Option<Box<dyn $crate::view::View>> {
                $view(style)
            }
        }
    };
    (@inherited inherited) => {
        true
    };
    (@inherited) => {
        false
    };
}

// ============================================================================
// StyleProp
// ============================================================================

pub trait StyleProp: Default + Copy + 'static {
    type Type: StylePropValue;
    fn key() -> StyleKey;
    fn prop_ref() -> StylePropRef {
        StylePropRef { key: Self::key() }
    }
    fn default_value() -> Self::Type;
}

pub(crate) type InterpolateFn =
    fn(val1: &dyn Any, val2: &dyn Any, time: f64) -> Option<Rc<dyn Any>>;

/// Function pointer type for computing content hash of a style value.
pub(crate) type HashAnyFn = fn(val: &dyn Any) -> u64;

/// Function pointer type for comparing two style values for equality.
pub(crate) type EqAnyFn = fn(val1: &dyn Any, val2: &dyn Any) -> bool;
/// Function pointer type for resolving a stored inherited property into a concrete value.
pub(crate) type ResolveInheritedAnyFn = fn(val: &Rc<dyn Any>, style: &Style) -> Rc<dyn Any>;

#[derive(Debug)]
pub struct StylePropInfo {
    pub(crate) name: fn() -> &'static str,
    pub(crate) inherited: bool,
    #[allow(unused)]
    pub(crate) default_as_any: fn() -> Rc<dyn Any>,
    pub(crate) interpolate: InterpolateFn,
    pub(crate) debug_any: fn(val: &dyn Any) -> String,
    pub(crate) debug_view: fn(val: &dyn Any) -> Option<Box<dyn View>>,
    pub(crate) transition_key: StyleKey,
    /// Computes a content-based hash for a style value.
    pub(crate) hash_any: HashAnyFn,
    /// Compares two style values for equality.
    pub(crate) eq_any: EqAnyFn,
    /// Resolves a stored property value for inheritance propagation.
    pub(crate) resolve_inherited_any: ResolveInheritedAnyFn,
}

impl StylePropInfo {
    pub const fn new<Name, T: StylePropValue + 'static>(
        inherited: bool,
        default_as_any: fn() -> Rc<dyn Any>,
        transition_key: StyleKey,
    ) -> Self {
        StylePropInfo {
            name: || std::any::type_name::<Name>(),
            inherited,
            default_as_any,
            debug_any: |val| {
                if let Some(v) = val.downcast_ref::<StyleMapValue<T>>() {
                    match v {
                        StyleMapValue::Val(v) | StyleMapValue::Animated(v) => format!("{v:?}"),
                        StyleMapValue::Context(_) => "Context(..)".to_owned(),
                        StyleMapValue::Unset => "Unset".to_owned(),
                    }
                } else {
                    panic!(
                        "expected type {} for property {}",
                        type_name::<T>(),
                        std::any::type_name::<Name>(),
                    )
                }
            },
            interpolate: |val1, val2, time| {
                if let (Some(v1), Some(v2)) = (
                    val1.downcast_ref::<StyleMapValue<T>>(),
                    val2.downcast_ref::<StyleMapValue<T>>(),
                ) {
                    if let (
                        StyleMapValue::Val(v1) | StyleMapValue::Animated(v1),
                        StyleMapValue::Val(v2) | StyleMapValue::Animated(v2),
                    ) = (v1, v2)
                    {
                        v1.interpolate(v2, time)
                            .map(|val| Rc::new(StyleMapValue::Animated(val)) as Rc<dyn Any>)
                    } else {
                        None
                    }
                } else {
                    panic!(
                        "expected type {} for property {}. Got typeids {:?} and {:?}",
                        type_name::<T>(),
                        std::any::type_name::<Name>(),
                        val1.type_id(),
                        val2.type_id()
                    )
                }
            },
            debug_view: |val| {
                if let Some(v) = val.downcast_ref::<StyleMapValue<T>>() {
                    match v {
                        StyleMapValue::Val(v) | StyleMapValue::Animated(v) => v.debug_view(),
                        StyleMapValue::Context(_) => Some(Label::new("Context(..)").into_any()),
                        StyleMapValue::Unset => Some(Label::new("Unset").into_any()),
                    }
                } else {
                    panic!(
                        "expected type {} for property {}",
                        type_name::<T>(),
                        std::any::type_name::<Name>(),
                    )
                }
            },
            transition_key,
            hash_any: |val| {
                if let Some(v) = val.downcast_ref::<StyleMapValue<T>>() {
                    match v {
                        StyleMapValue::Val(v) | StyleMapValue::Animated(v) => v.content_hash(),
                        StyleMapValue::Context(_) => 1,
                        StyleMapValue::Unset => 0, // Stable hash for unset
                    }
                } else {
                    panic!(
                        "expected type {} for property {}",
                        type_name::<T>(),
                        std::any::type_name::<Name>(),
                    )
                }
            },
            eq_any: |val1, val2| {
                if let (Some(v1), Some(v2)) = (
                    val1.downcast_ref::<StyleMapValue<T>>(),
                    val2.downcast_ref::<StyleMapValue<T>>(),
                ) {
                    match (v1, v2) {
                        (
                            StyleMapValue::Val(a) | StyleMapValue::Animated(a),
                            StyleMapValue::Val(b) | StyleMapValue::Animated(b),
                        ) => a == b,
                        (StyleMapValue::Unset, StyleMapValue::Unset) => true,
                        _ => false,
                    }
                } else {
                    panic!(
                        "expected type {} for property {}. Got typeids {:?} and {:?}",
                        type_name::<T>(),
                        std::any::type_name::<Name>(),
                        val1.type_id(),
                        val2.type_id()
                    )
                }
            },
            resolve_inherited_any: |val, style| match val
                .downcast_ref::<StyleMapValue<T>>()
                .unwrap_or_else(|| {
                    panic!(
                        "expected type {} for property {}",
                        type_name::<T>(),
                        std::any::type_name::<Name>(),
                    )
                }) {
                StyleMapValue::Val(_) | StyleMapValue::Unset => Rc::clone(val),
                StyleMapValue::Animated(value) => Rc::new(StyleMapValue::Val(value.clone())),
                StyleMapValue::Context(context_value) => {
                    Rc::new(StyleMapValue::Val(context_value.resolve(style)))
                }
            },
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct StylePropRef {
    pub key: StyleKey,
}

impl StylePropRef {
    pub(crate) fn info(&self) -> &StylePropInfo {
        if let StyleKeyInfo::Prop(prop) = self.key.info {
            prop
        } else {
            panic!()
        }
    }
}

// ============================================================================
// StylePropReader
// ============================================================================

pub trait StylePropReader {
    type State: Debug;
    type Type: Clone;

    /// Reads the property from the style.
    /// Returns true if the property changed.
    fn read(
        state: &mut Self::State,
        style: &Style,
        now: &Instant,
        request_transition: &mut bool,
    ) -> bool;

    fn get(state: &Self::State) -> Self::Type;
    fn new() -> Self::State;
    #[inline]
    fn is_default(_state: &Self::State) -> bool {
        false
    }
}

impl<P: StyleProp> StylePropReader for P {
    type State = (P::Type, TransitionState<P::Type>);
    type Type = P::Type;

    // returns true if the value has changed
    #[inline]
    fn read(
        state: &mut Self::State,
        style: &Style,
        now: &Instant,
        request_transition: &mut bool,
    ) -> bool {
        // Ultra-fast path: key is guaranteed absent from style (via 128-bit bloom filter),
        // the extractor already holds the default value, and there are no transitions.
        if !style.might_contain_key(P::key()) {
            if state.1.is_default() && !style.has_transitions() && state.1.is_idle() {
                state.1.mark_initial();
                return false;
            }
            // Key is absent from style, but we either had a non-default value or transition state.
            state.1.read(style.get_transition::<P>());
            let mut changed = false;
            if !state.1.is_default {
                let new = P::default_value();
                if new != state.0 {
                    state.1.transition(&Self::get(state), &new);
                    state.0 = new;
                    changed = true;
                }
                state.1.set_is_default(true);
            }
            return changed | state.1.step(now, request_transition);
        }

        // get the style property
        let style_value = style.get_prop_style_value::<P>();
        let mut prop_animated = false;
        let (new, is_default) = match style_value {
            StyleValue::Context(_) => {
                unreachable!("context values should resolve during property reads")
            }
            StyleValue::Animated(val) => {
                *request_transition = true;
                prop_animated = true;
                (val, false)
            }
            StyleValue::Val(val) => (val, false),
            StyleValue::Unset | StyleValue::Base => {
                if state.1.is_default() && !style.has_transitions() && state.1.is_idle() {
                    state.1.mark_initial();
                    return false;
                }
                (P::default_value(), true)
            }
        };
        // set the transition state to the transition if one is found
        state.1.read(style.get_transition::<P>());

        // there is a previously stored value in state.0. if the values are different, a transition should be started if there is one
        let changed = new != state.0;
        if changed && !prop_animated {
            state.1.transition(&Self::get(state), &new);
            state.0 = new;
        } else if prop_animated {
            state.0 = new;
        }
        state.1.set_is_default(is_default);
        changed | state.1.step(now, request_transition)
    }

    // get the current value from the transition state if one is active, else just return the value that was read from the style map
    #[inline]
    fn get(state: &Self::State) -> Self::Type {
        state.1.get(&state.0)
    }

    fn new() -> Self::State {
        (P::default_value(), TransitionState::default())
    }

    #[inline]
    fn is_default(state: &Self::State) -> bool {
        state.1.is_default()
    }
}

impl<P: StyleProp> StylePropReader for Option<P> {
    type State = Option<P::Type>;
    type Type = Option<P::Type>;
    #[inline]
    fn read(
        state: &mut Self::State,
        style: &Style,
        _now: &Instant,
        _transition: &mut bool,
    ) -> bool {
        if !style.might_contain_key(P::key()) {
            if state.is_none() {
                return false;
            }
            *state = None;
            return true;
        }
        let new = style.get_prop::<P>();
        let changed = new != *state;
        *state = new;
        changed
    }
    #[inline]
    fn get(state: &Self::State) -> Self::Type {
        state.clone()
    }
    fn new() -> Self::State {
        None
    }
    #[inline]
    fn is_default(state: &Self::State) -> bool {
        state.is_none()
    }
}

// ============================================================================
// Compact extractor storage for large style property types
// ============================================================================

pub(crate) trait CompactStorage<T: StylePropValue>: Clone + Debug {
    fn from_value(val: T) -> Self;
    fn to_value(&self) -> T;
    fn eq_value(&self, val: &T) -> bool;
}

#[derive(Clone, Debug)]
pub(crate) enum CompactBrush {
    Solid(peniko::Color),
    Gradient(Box<peniko::Gradient>),
    Image(Box<peniko::ImageBrush>),
}

impl CompactStorage<peniko::Brush> for CompactBrush {
    #[inline]
    fn from_value(val: peniko::Brush) -> Self {
        match val {
            peniko::Brush::Solid(c) => Self::Solid(c),
            peniko::Brush::Gradient(g) => Self::Gradient(Box::new(g)),
            peniko::Brush::Image(i) => Self::Image(Box::new(i)),
        }
    }

    #[inline]
    fn to_value(&self) -> peniko::Brush {
        match self {
            Self::Solid(c) => peniko::Brush::Solid(*c),
            Self::Gradient(g) => peniko::Brush::Gradient((**g).clone()),
            Self::Image(i) => peniko::Brush::Image((**i).clone()),
        }
    }

    #[inline]
    fn eq_value(&self, val: &peniko::Brush) -> bool {
        match (self, val) {
            (Self::Solid(a), peniko::Brush::Solid(b)) => a == b,
            (Self::Gradient(a), peniko::Brush::Gradient(b)) => **a == *b,
            (Self::Image(a), peniko::Brush::Image(b)) => **a == *b,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompactOptionBrush(Option<CompactBrush>);

impl CompactStorage<Option<peniko::Brush>> for CompactOptionBrush {
    #[inline]
    fn from_value(val: Option<peniko::Brush>) -> Self {
        Self(val.map(CompactBrush::from_value))
    }

    #[inline]
    fn to_value(&self) -> Option<peniko::Brush> {
        self.0.as_ref().map(CompactBrush::to_value)
    }

    #[inline]
    fn eq_value(&self, val: &Option<peniko::Brush>) -> bool {
        match (&self.0, val) {
            (None, None) => true,
            (Some(a), Some(b)) => a.eq_value(b),
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
struct StrokeExtras {
    miter_limit: f64,
    dash_pattern: peniko::kurbo::Dashes,
    dash_offset: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct CompactStroke {
    width: f64,
    extras: Option<Box<StrokeExtras>>,
    caps_join: u8,
}

impl CompactStroke {
    #[inline]
    fn pack_caps_join(
        join: peniko::kurbo::Join,
        start_cap: peniko::kurbo::Cap,
        end_cap: peniko::kurbo::Cap,
    ) -> u8 {
        let j = match join {
            peniko::kurbo::Join::Bevel => 0u8,
            peniko::kurbo::Join::Miter => 1u8,
            peniko::kurbo::Join::Round => 2u8,
        };
        let s = match start_cap {
            peniko::kurbo::Cap::Butt => 0u8,
            peniko::kurbo::Cap::Square => 1u8,
            peniko::kurbo::Cap::Round => 2u8,
        };
        let e = match end_cap {
            peniko::kurbo::Cap::Butt => 0u8,
            peniko::kurbo::Cap::Square => 1u8,
            peniko::kurbo::Cap::Round => 2u8,
        };
        j | (s << 2) | (e << 4)
    }

    #[inline]
    fn unpack_caps_join(bits: u8) -> (peniko::kurbo::Join, peniko::kurbo::Cap, peniko::kurbo::Cap) {
        let join = match bits & 0b11 {
            0 => peniko::kurbo::Join::Bevel,
            1 => peniko::kurbo::Join::Miter,
            _ => peniko::kurbo::Join::Round,
        };
        let start_cap = match (bits >> 2) & 0b11 {
            0 => peniko::kurbo::Cap::Butt,
            1 => peniko::kurbo::Cap::Square,
            _ => peniko::kurbo::Cap::Round,
        };
        let end_cap = match (bits >> 4) & 0b11 {
            0 => peniko::kurbo::Cap::Butt,
            1 => peniko::kurbo::Cap::Square,
            _ => peniko::kurbo::Cap::Round,
        };
        (join, start_cap, end_cap)
    }
}

impl CompactStorage<peniko::kurbo::Stroke> for CompactStroke {
    #[inline]
    fn from_value(val: peniko::kurbo::Stroke) -> Self {
        let caps_join = Self::pack_caps_join(val.join, val.start_cap, val.end_cap);
        let extras =
            if val.miter_limit == 4.0 && val.dash_pattern.is_empty() && val.dash_offset == 0.0 {
                None
            } else {
                Some(Box::new(StrokeExtras {
                    miter_limit: val.miter_limit,
                    dash_pattern: val.dash_pattern,
                    dash_offset: val.dash_offset,
                }))
            };
        Self {
            width: val.width,
            extras,
            caps_join,
        }
    }

    #[inline]
    fn to_value(&self) -> peniko::kurbo::Stroke {
        let (join, start_cap, end_cap) = Self::unpack_caps_join(self.caps_join);
        let (miter_limit, dash_pattern, dash_offset) = match &self.extras {
            Some(ex) => (ex.miter_limit, ex.dash_pattern.clone(), ex.dash_offset),
            None => (4.0, peniko::kurbo::Dashes::new(), 0.0),
        };
        peniko::kurbo::Stroke {
            width: self.width,
            join,
            miter_limit,
            start_cap,
            end_cap,
            dash_pattern,
            dash_offset,
        }
    }

    #[inline]
    fn eq_value(&self, val: &peniko::kurbo::Stroke) -> bool {
        if self.width != val.width
            || self.caps_join != Self::pack_caps_join(val.join, val.start_cap, val.end_cap)
        {
            return false;
        }
        match &self.extras {
            None => val.miter_limit == 4.0 && val.dash_pattern.is_empty() && val.dash_offset == 0.0,
            Some(ex) => {
                ex.miter_limit == val.miter_limit
                    && ex.dash_offset == val.dash_offset
                    && ex.dash_pattern == val.dash_pattern
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CompactBoxShadows(Option<Box<smallvec::SmallVec<[super::BoxShadow; 3]>>>);

impl CompactStorage<smallvec::SmallVec<[super::BoxShadow; 3]>> for CompactBoxShadows {
    #[inline]
    fn from_value(val: smallvec::SmallVec<[super::BoxShadow; 3]>) -> Self {
        if val.is_empty() {
            Self(None)
        } else {
            Self(Some(Box::new(val)))
        }
    }

    #[inline]
    fn to_value(&self) -> smallvec::SmallVec<[super::BoxShadow; 3]> {
        match &self.0 {
            Some(v) => (**v).clone(),
            None => smallvec::SmallVec::new(),
        }
    }

    #[inline]
    fn eq_value(&self, val: &smallvec::SmallVec<[super::BoxShadow; 3]>) -> bool {
        match &self.0 {
            None => val.is_empty(),
            Some(v) => **v == *val,
        }
    }
}

/// A `StylePropReader` adapter that stores `P::Type` in compact representation `S`
/// while exposing the exact same `StylePropReader::Type = P::Type` API.
pub(crate) struct CompactProp<P, S>(std::marker::PhantomData<(P, S)>);

impl<P, S> Clone for CompactProp<P, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P, S> Copy for CompactProp<P, S> {}

impl<P, S> Debug for CompactProp<P, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CompactProp")
    }
}

impl<P, S> StylePropReader for CompactProp<P, S>
where
    P: StyleProp,
    S: CompactStorage<P::Type>,
{
    type State = (S, TransitionState<P::Type>);
    type Type = P::Type;

    #[inline]
    fn read(
        state: &mut Self::State,
        style: &Style,
        now: &Instant,
        request_transition: &mut bool,
    ) -> bool {
        if !style.might_contain_key(P::key()) {
            if state.1.is_default() && !style.has_transitions() && state.1.is_idle() {
                state.1.mark_initial();
                return false;
            }
            state.1.read(style.get_transition::<P>());
            let mut changed = false;
            if !state.1.is_default {
                let new = P::default_value();
                if !state.0.eq_value(&new) {
                    state.1.transition(&Self::get(state), &new);
                    state.0 = S::from_value(new);
                    changed = true;
                }
                state.1.set_is_default(true);
            }
            return changed | state.1.step(now, request_transition);
        }

        let style_value = style.get_prop_style_value::<P>();
        let mut prop_animated = false;
        let (new, is_default) = match style_value {
            StyleValue::Context(_) => {
                unreachable!("context values should resolve during property reads")
            }
            StyleValue::Animated(val) => {
                *request_transition = true;
                prop_animated = true;
                (val, false)
            }
            StyleValue::Val(val) => (val, false),
            StyleValue::Unset | StyleValue::Base => {
                if state.1.is_default() && !style.has_transitions() && state.1.is_idle() {
                    state.1.mark_initial();
                    return false;
                }
                (P::default_value(), true)
            }
        };
        state.1.read(style.get_transition::<P>());

        let changed = !state.0.eq_value(&new);
        if changed && !prop_animated {
            state.1.transition(&Self::get(state), &new);
            state.0 = S::from_value(new);
        } else if prop_animated {
            state.0 = S::from_value(new);
        }
        state.1.set_is_default(is_default);
        changed | state.1.step(now, request_transition)
    }

    #[inline]
    fn get(state: &Self::State) -> Self::Type {
        if state.1.is_active() {
            state.1.get(&state.0.to_value())
        } else {
            state.0.to_value()
        }
    }

    fn new() -> Self::State {
        (
            S::from_value(P::default_value()),
            TransitionState::default(),
        )
    }

    #[inline]
    fn is_default(state: &Self::State) -> bool {
        state.1.is_default()
    }
}

// ============================================================================
// ExtractorField
// ============================================================================

#[derive(Clone)]
pub struct ExtractorField<R: StylePropReader> {
    state: R::State,
}

impl<R: StylePropReader> Debug for ExtractorField<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.state.fmt(f)
    }
}

impl<R: StylePropReader> ExtractorField<R> {
    #[inline]
    pub fn read(&mut self, style: &Style, now: &Instant, request_transition: &mut bool) -> bool {
        R::read(&mut self.state, style, now, request_transition)
    }
    #[inline]
    pub fn get(&self) -> R::Type {
        R::get(&self.state)
    }
    #[inline]
    pub fn is_default(&self) -> bool {
        R::is_default(&self.state)
    }
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self { state: R::new() }
    }
}

impl<R: StylePropReader> PartialEq for ExtractorField<R>
where
    R::Type: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl<R: StylePropReader> Eq for ExtractorField<R> where R::Type: Eq {}

impl<R: StylePropReader> std::hash::Hash for ExtractorField<R>
where
    R::Type: std::hash::Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.get().hash(state)
    }
}

// ============================================================================
// Macros
// ============================================================================

#[macro_export]
macro_rules! prop {
    ($(#[$meta:meta])* $v:vis $name:ident: $ty:ty { $($options:tt)* } = $default:expr
    ) => {
        $(#[$meta])*
        #[derive(Default, Copy, Clone)]
        #[allow(missing_docs)]
        $v struct $name;
        impl $crate::style::StyleProp for $name {
            type Type = $ty;
            fn key() -> $crate::style::StyleKey {
                static TRANSITION_INFO: $crate::style::StyleKeyInfo = $crate::style::StyleKeyInfo::Transition;
                static INFO: $crate::style::StyleKeyInfo = $crate::style::StyleKeyInfo::Prop($crate::style::StylePropInfo::new::<$name, $ty>(
                    prop!([impl inherited][$($options)*]),
                    || std::rc::Rc::new($crate::style::StyleMapValue::Val($name::default_value())),
                    $crate::style::StyleKey { info: &TRANSITION_INFO },
                ));
                $crate::style::StyleKey { info: &INFO }
            }
            fn default_value() -> Self::Type {
                $default
            }
        }
    };
    ([impl inherited][inherited]) => {
        true
    };
    ([impl inherited][]) => {
        false
    };
}

#[macro_export]
macro_rules! prop_extractor {
    (
        $(#[$attrs:meta])* $vis:vis $name:ident {
            $($prop_vis:vis $prop:ident: $reader:ty),*
            $(,)?
        }
    ) => {
        #[derive(Debug, Clone)]
        $(#[$attrs])?
        $vis struct $name {
            $(
                $prop_vis $prop: $crate::style::ExtractorField<$reader>,
            )*
        }

        impl $name {
            #[allow(dead_code)]
            $vis fn read_style(&mut self, cx: &mut $crate::context::StyleCx, style: &$crate::style::Style) -> bool {
                self.read_style_for(cx, style, cx.current_view().get_element_id())
            }

            #[allow(dead_code)]
            $vis fn read_style_for(
                &mut self,
                cx: &mut $crate::context::StyleCx,
                style: &$crate::style::Style,
                target: impl Into<$crate::ElementId>,
            ) -> bool {
                let mut transition = false;
                let changed = false $(
                    | self.$prop.read(style, &cx.now(), &mut transition)
                )*;
                if transition {
                    cx.request_transition_for(target);
                }
                changed
            }

           #[allow(dead_code)]
            $vis fn read(&mut self, cx: &mut $crate::context::StyleCx) -> bool {
                self.read_for(cx, cx.current_view().get_element_id())
            }

           #[allow(dead_code)]
            $vis fn read_for(
                &mut self,
                cx: &mut $crate::context::StyleCx,
                target: impl Into<$crate::ElementId>,
            ) -> bool {
                let mut transition = false;
                let changed = self.read_explicit(
                    &cx.direct_style(),
                    &cx.now(),
                    &mut transition,
                );
                if transition {
                    cx.request_transition_for(target);
                }
                changed
            }

            #[allow(dead_code)]
            $vis fn read_explicit(
                &mut self,
                style: &$crate::style::Style,
                #[cfg(not(target_arch = "wasm32"))]
                now: &std::time::Instant,
                #[cfg(target_arch = "wasm32")]
                now: &web_time::Instant,
                request_transition: &mut bool
            ) -> bool {
                false $(| self.$prop.read(style, now, request_transition))*
            }

            $($prop_vis fn $prop(&self) -> <$reader as $crate::style::StylePropReader>::Type
            {
                self.$prop.get()
            })*
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    $(
                        $prop: $crate::style::ExtractorField::new(),
                    )*
                }
            }
        }
    };
}

// ============================================================================
// StyleKey
// ============================================================================

#[derive(Debug)]
pub enum StyleKeyInfo {
    Transition,
    Prop(StylePropInfo),
    Selector(StyleSelectors),
    Class(StyleClassInfo),
    DebugGroup(StyleDebugGroupInfo),
    DeferredEffects,
    /// Storage for parameterized structural selectors (`:first-child`, `:nth-child(...)`, etc.).
    StructuralSelectors,
    /// Storage for parameterized responsive selectors (`min/max/range` window width).
    ResponsiveSelectors,
}

pub(crate) static STRUCTURAL_SELECTORS_INFO: StyleKeyInfo = StyleKeyInfo::StructuralSelectors;
pub(crate) static RESPONSIVE_SELECTORS_INFO: StyleKeyInfo = StyleKeyInfo::ResponsiveSelectors;

#[derive(Copy, Clone)]
pub struct StyleKey {
    pub info: &'static StyleKeyInfo,
}

impl StyleKey {
    #[inline]
    pub(crate) fn bloom_bit(self) -> u128 {
        let p = self.info as *const StyleKeyInfo as usize;
        // Mix the static pointer address into a 7-bit bucket (0..127).
        let h = (p.wrapping_mul(0x9e37_79b9_7f4a_7c15_u64 as usize)) >> (usize::BITS - 7);
        1u128 << h
    }

    pub(crate) fn debug_any(&self, value: &dyn Any) -> String {
        match self.info {
            StyleKeyInfo::Selector(selectors) => selectors.debug_string(),
            StyleKeyInfo::Transition
            | StyleKeyInfo::DebugGroup(_)
            | StyleKeyInfo::DeferredEffects
            | StyleKeyInfo::StructuralSelectors
            | StyleKeyInfo::ResponsiveSelectors => String::new(),
            StyleKeyInfo::Class(info) => (info.name)().to_string(),
            StyleKeyInfo::Prop(v) => (v.debug_any)(value),
        }
    }
    pub(crate) fn inherited(&self) -> bool {
        match self.info {
            StyleKeyInfo::Selector(..)
            | StyleKeyInfo::Transition
            | StyleKeyInfo::DeferredEffects
            | StyleKeyInfo::StructuralSelectors
            | StyleKeyInfo::ResponsiveSelectors => false,
            StyleKeyInfo::Class(..) => true,
            StyleKeyInfo::DebugGroup(v) => v.inherited,
            StyleKeyInfo::Prop(v) => v.inherited,
        }
    }
}

impl PartialEq for StyleKey {
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self.info, other.info)
    }
}

impl Hash for StyleKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.info as *const _ as usize)
    }
}

impl Eq for StyleKey {}

impl Debug for StyleKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.info {
            StyleKeyInfo::Selector(selectors) => {
                write!(f, "selectors: {}", selectors.debug_string())
            }
            StyleKeyInfo::Transition => write!(f, "transition"),
            StyleKeyInfo::DeferredEffects => write!(f, "DeferredEffects"),
            StyleKeyInfo::StructuralSelectors => write!(f, "StructuralSelectors"),
            StyleKeyInfo::ResponsiveSelectors => write!(f, "ResponsiveSelectors"),
            StyleKeyInfo::Class(v) => write!(f, "{}", (v.name)()),
            StyleKeyInfo::DebugGroup(v) => write!(f, "{}", (v.name)()),
            StyleKeyInfo::Prop(v) => write!(f, "{}", (v.name)()),
        }
    }
}
