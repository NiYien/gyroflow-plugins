// SPDX-License-Identifier: GPL-3.0-or-later

use ofx::*;

enum PendingValue {
    String { param: ParamHandle<String>, expected: String, value: String },
    Bool { param: ParamHandle<bool>, expected: bool, value: bool },
    F64 { param: ParamHandle<f64>, expected: f64, value: f64 },
    I32 { param: ParamHandle<i32>, expected: i32, value: i32 },
}

impl PendingValue {
    fn key(&self) -> usize {
        match self {
            Self::String { param, .. } => param.handle() as usize,
            Self::Bool { param, .. } => param.handle() as usize,
            Self::F64 { param, .. } => param.handle() as usize,
            Self::I32 { param, .. } => param.handle() as usize,
        }
    }

    fn commit(self) -> ofx::Result<()> {
        match self {
            Self::String { param, expected, value } => {
                if param.get_value()? == expected { param.set_value(value)?; }
            }
            Self::Bool { param, expected, value } => {
                if param.get_value()? == expected { param.set_value(value)?; }
            }
            Self::F64 { param, expected, value } => {
                if param.get_value()? == expected { param.set_value(value)?; }
            }
            Self::I32 { param, expected, value } => {
                if param.get_value()? == expected { param.set_value(value)?; }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Property {
    Label,
    Hint,
    Enabled,
    Visible,
}

struct PendingProperty {
    key: usize,
    property: Property,
    commit: Box<dyn FnOnce() -> ofx::Result<()> + Send>,
}

struct PendingKeyframes {
    param: ParamHandle<f64>,
    clear: bool,
    keys: Vec<(f64, f64)>,
}

fn upsert_key(keys: &mut Vec<(f64, f64)>, host_frame: f64, value: f64) {
    if let Some(existing) = keys.iter_mut().find(|(t, _)| (*t - host_frame).abs() <= 1e-9) {
        *existing = (host_frame, value);
    } else {
        let pos = keys.partition_point(|(t, _)| *t < host_frame);
        keys.insert(pos, (host_frame, value));
    }
}

impl PendingKeyframes {
    fn key(&self) -> usize {
        self.param.handle() as usize
    }

    fn clear_existing(&self) -> ofx::Result<()> {
        if self.clear {
            self.param.delete_all_keys()?;
        }
        Ok(())
    }

    fn commit_keys(self) -> ofx::Result<()> {
        for (time, value) in self.keys {
            self.param.set_value_at_time(time, value)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct PendingHostValues {
    values: Vec<PendingValue>,
    keyframes: Vec<PendingKeyframes>,
    properties: Vec<PendingProperty>,
}

macro_rules! scalar_methods {
    ($peek:ident, $defer:ident, $variant:ident, $ty:ty) => {
        pub(crate) fn $peek(&self, param: &ParamHandle<$ty>) -> Option<$ty> {
            self.values.iter().find_map(|pending| match pending {
                PendingValue::$variant { param: saved, value, .. }
                    if saved.handle() == param.handle() => Some(value.clone()),
                _ => None,
            })
        }

        pub(crate) fn $defer(&mut self, param: &ParamHandle<$ty>, value: $ty) -> ofx::Result<()> {
            let key = param.handle() as usize;
            if let Some(index) = self.values.iter().position(|pending| pending.key() == key) {
                if let PendingValue::$variant { expected, value: queued, .. } = &mut self.values[index] {
                    // The first host value remains the baseline across repeated renders.
                    if value == *expected {
                        self.values.remove(index);
                    } else if value != *queued {
                        *queued = value;
                    }
                    return Ok(());
                }
                return Err(ofx::Error::InvalidValue);
            }
            let expected = param.get_value()?;
            if expected != value {
                self.values.push(PendingValue::$variant { param: param.clone(), expected, value });
            }
            Ok(())
        }
    };
}

impl PendingHostValues {
    scalar_methods!(peek_string, defer_string, String, String);
    scalar_methods!(peek_bool, defer_bool, Bool, bool);
    scalar_methods!(peek_f64, defer_f64, F64, f64);
    scalar_methods!(peek_i32, defer_i32, I32, i32);

    pub(crate) fn defer_clear_keyframes(&mut self, param: &ParamHandle<f64>) {
        let key = param.handle() as usize;
        if let Some(pending) = self.keyframes.iter_mut().find(|pending| pending.key() == key) {
            pending.clear = true;
            pending.keys.clear();
        } else {
            self.keyframes.push(PendingKeyframes {
                param: param.clone(),
                clear: true,
                keys: Vec::new(),
            });
        }
    }

    pub(crate) fn defer_keyframe(&mut self, param: &ParamHandle<f64>, host_frame: f64, value: f64) {
        let key = param.handle() as usize;
        if let Some(pending) = self.keyframes.iter_mut().find(|pending| pending.key() == key) {
            upsert_key(&mut pending.keys, host_frame, value);
        } else {
            self.keyframes.push(PendingKeyframes {
                param: param.clone(),
                clear: false,
                keys: vec![(host_frame, value)],
            });
        }
    }

    pub(crate) fn peek_keyframes(&self, param: &ParamHandle<f64>) -> Option<&[(f64, f64)]> {
        let key = param.handle() as usize;
        self.keyframes
            .iter()
            .find(|pending| pending.key() == key)
            .map(|pending| pending.keys.as_slice())
    }

    pub(crate) fn peek_keyframe_at_time(&self, param: &ParamHandle<f64>, host_frame: f64) -> Option<f64> {
        let keys = self.peek_keyframes(param)?;
        let &(first_t, first_v) = keys.first()?;
        if keys.len() == 1 || host_frame <= first_t {
            return Some(first_v);
        }
        let &(last_t, last_v) = keys.last()?;
        if host_frame >= last_t {
            return Some(last_v);
        }
        for pair in keys.windows(2) {
            let (t0, v0) = pair[0];
            let (t1, v1) = pair[1];
            if host_frame <= t1 {
                let span = t1 - t0;
                if span.abs() <= f64::EPSILON {
                    return Some(v1);
                }
                let alpha = (host_frame - t0) / span;
                return Some(v0 + (v1 - v0) * alpha);
            }
        }
        Some(last_v)
    }

    pub(crate) fn forget_handle(&mut self, key: usize) {
        self.values.retain(|pending| pending.key() != key);
        self.keyframes.retain(|pending| pending.key() != key);
    }

    pub(crate) fn forget<T: ParamHandleValue>(&mut self, param: &ParamHandle<T>) {
        self.forget_handle(param.handle() as usize);
    }

    fn defer_property(&mut self, key: usize, property: Property, commit: Box<dyn FnOnce() -> ofx::Result<()> + Send>) {
        if let Some(pending) = self.properties.iter_mut().find(|pending| pending.key == key && pending.property == property) {
            pending.commit = commit;
        } else {
            self.properties.push(PendingProperty { key, property, commit });
        }
    }

    fn forget_property(&mut self, key: usize, property: Property) {
        self.properties.retain(|pending| pending.key != key || pending.property != property);
    }

    pub(crate) fn defer_label<T: ParamHandleValue + Send + 'static>(&mut self, param: &ParamHandle<T>, value: &str) -> ofx::Result<()> {
        if param.get_label()? == value {
            self.forget_property(param.handle() as usize, Property::Label);
            return Ok(());
        }
        let mut param = param.clone();
        let value = value.to_owned();
        self.defer_property(param.handle() as usize, Property::Label, Box::new(move || {
            if param.get_label()? != value { param.set_label(&value)?; }
            Ok(())
        }));
        Ok(())
    }

    pub(crate) fn defer_hint<T: ParamHandleValue + Send + 'static>(&mut self, param: &ParamHandle<T>, value: &str) -> ofx::Result<()> {
        if param.get_hint()? == value {
            self.forget_property(param.handle() as usize, Property::Hint);
            return Ok(());
        }
        let mut param = param.clone();
        let value = value.to_owned();
        self.defer_property(param.handle() as usize, Property::Hint, Box::new(move || {
            if param.get_hint()? != value { param.set_hint(&value)?; }
            Ok(())
        }));
        Ok(())
    }

    pub(crate) fn defer_enabled<T: ParamHandleValue + Send + 'static>(&mut self, param: &ParamHandle<T>, value: bool) -> ofx::Result<()> {
        if param.get_enabled()? == value {
            self.forget_property(param.handle() as usize, Property::Enabled);
            return Ok(());
        }
        let mut param = param.clone();
        self.defer_property(param.handle() as usize, Property::Enabled, Box::new(move || {
            if param.get_enabled()? != value { param.set_enabled(value)?; }
            Ok(())
        }));
        Ok(())
    }

    pub(crate) fn defer_visible<T: ParamHandleValue + Send + 'static>(&mut self, param: &ParamHandle<T>, value: bool) -> ofx::Result<()> {
        if param.get_secret()? != value {
            self.forget_property(param.handle() as usize, Property::Visible);
            return Ok(());
        }
        let mut param = param.clone();
        self.defer_property(param.handle() as usize, Property::Visible, Box::new(move || {
            if param.get_secret()? == value { param.set_secret(!value)?; }
            Ok(())
        }));
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> ofx::Result<()> {
        // Host setters may synchronously notify the plugin, so detach all queues first.
        // Clear existing keyframes before committing scalar values so hosts do not retain
        // stale keys or auto-key scalar defaults, then apply new keyframes and properties.
        let values = std::mem::take(&mut self.values);
        let keyframes = std::mem::take(&mut self.keyframes);
        let properties = std::mem::take(&mut self.properties);
        let mut first_error = None;
        for keyframe in &keyframes {
            if let Err(error) = keyframe.clear_existing() { first_error.get_or_insert(error); }
        }
        for value in values {
            if let Err(error) = value.commit() { first_error.get_or_insert(error); }
        }
        for keyframe in keyframes {
            if let Err(error) = keyframe.commit_keys() { first_error.get_or_insert(error); }
        }
        for property in properties {
            if let Err(error) = (property.commit)() { first_error.get_or_insert(error); }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) fn clear(&mut self) {
        self.values.clear();
        self.keyframes.clear();
        self.properties.clear();
    }

    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        (self.values.len(), self.keyframes.len(), self.properties.len())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty() && self.keyframes.is_empty() && self.properties.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_char;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

    struct StubParamState {
        enabled: AtomicI32,
        cleared: AtomicUsize,
    }

    unsafe extern "C" fn stub_prop_get_int(
        props: OfxPropertySetHandle,
        _name: *const c_char,
        _index: i32,
        out: *mut i32,
    ) -> OfxStatus {
        let state = unsafe { &*(props as *const StubParamState) };
        unsafe { *out = state.enabled.load(Ordering::SeqCst); }
        eOfxStatus_OK
    }

    unsafe extern "C" fn stub_prop_set_int(
        props: OfxPropertySetHandle,
        _name: *const c_char,
        _index: i32,
        value: i32,
    ) -> OfxStatus {
        let state = unsafe { &*(props as *const StubParamState) };
        state.enabled.store(value, Ordering::SeqCst);
        eOfxStatus_OK
    }

    unsafe extern "C" fn stub_delete_all_keys(handle: OfxParamHandle) -> OfxStatus {
        let state = unsafe { &*(handle as *const StubParamState) };
        state.cleared.fetch_add(1, Ordering::SeqCst);
        eOfxStatus_OK
    }

    fn make_f64_param(state: &StubParamState) -> ParamHandle<f64> {
        let mut prop_suite: OfxPropertySuiteV1 = unsafe { std::mem::zeroed() };
        prop_suite.propGetInt = Some(stub_prop_get_int);
        prop_suite.propSetInt = Some(stub_prop_set_int);
        let mut param_suite: OfxParameterSuiteV1 = unsafe { std::mem::zeroed() };
        param_suite.paramDeleteAllKeys = Some(stub_delete_all_keys);
        let ptr = state as *const StubParamState;
        ParamHandle::new(
            ptr as OfxParamHandle,
            ptr as OfxPropertySetHandle,
            Arc::new(prop_suite),
            Arc::new(param_suite),
        )
    }

    #[test]
    fn keyframe_queue_tracks_clear_push_peek_forget_and_flush() {
        let state_a = Box::new(StubParamState { enabled: AtomicI32::new(0), cleared: AtomicUsize::new(0) });
        let state_b = Box::new(StubParamState { enabled: AtomicI32::new(1), cleared: AtomicUsize::new(0) });
        let param_a = make_f64_param(&state_a);
        let param_b = make_f64_param(&state_b);

        let mut pending = PendingHostValues::default();
        assert!(pending.is_empty());
        assert_eq!(pending.counts(), (0, 0, 0));

        // Seed scalar value directly for param_a and keyframe entries for both params.
        pending.values.push(PendingValue::F64 { param: param_a.clone(), expected: 1.0, value: 2.5 });
        pending.defer_clear_keyframes(&param_a);
        assert_eq!(pending.peek_keyframes(&param_a), Some(&[][..]));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 10.0), None);

        // Out-of-order insertion and duplicate-frame overwrite keep keys sorted.
        pending.defer_keyframe(&param_a, 20.0, 2.0);
        pending.defer_keyframe(&param_a, 10.0, 1.25);
        pending.defer_keyframe(&param_a, 20.0, 1.50);
        assert_eq!(pending.peek_keyframes(&param_a), Some(&[(10.0, 1.25), (20.0, 1.50)][..]));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 5.0), Some(1.25));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 10.0), Some(1.25));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 15.0), Some(1.375));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 20.0), Some(1.50));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 30.0), Some(1.50));

        // A second clear resets previously queued keys for that parameter.
        pending.defer_clear_keyframes(&param_a);
        assert_eq!(pending.peek_keyframes(&param_a), Some(&[][..]));
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 15.0), None);

        pending.defer_clear_keyframes(&param_b);
        pending.defer_keyframe(&param_b, 5.0, 42.0);
        assert_eq!(pending.peek_keyframe_at_time(&param_b, 0.0), Some(42.0));
        assert_eq!(pending.peek_keyframe_at_time(&param_b, 10.0), Some(42.0));
        // Queuing enabled=true then reverting to false (matches host state) cancels the property write.
        pending.defer_enabled(&param_a, true).unwrap();
        pending.defer_enabled(&param_a, false).unwrap();
        // Queuing enabled=false on state_b stays pending.
        pending.defer_enabled(&param_b, false).unwrap();
        assert_eq!(pending.counts(), (1, 2, 1));
        assert!(!pending.is_empty());

        // Forgetting param_a removes its queued value and keyframes while keeping param_b intact.
        pending.forget_handle(param_a.handle() as usize);
        assert_eq!(pending.peek_keyframes(&param_a), None);
        assert_eq!(pending.peek_keyframe_at_time(&param_a, 15.0), None);
        assert_eq!(pending.peek_keyframes(&param_b), Some(&[(5.0, 42.0)][..]));
        assert_eq!(pending.counts(), (0, 1, 1));

        // Flushing empties all queues and clears param_b without touching param_a keyframes.
        pending.keyframes[0].keys.clear();
        pending.flush().unwrap();
        assert_eq!(state_a.cleared.load(Ordering::SeqCst), 0);
        assert_eq!(state_b.cleared.load(Ordering::SeqCst), 1);
        assert_eq!(state_b.enabled.load(Ordering::SeqCst), 0);
        assert!(pending.is_empty());

        pending.defer_clear_keyframes(&param_a);
        pending.defer_enabled(&param_a, true).unwrap();
        pending.clear();
        assert!(pending.is_empty());
        assert_eq!(pending.counts(), (0, 0, 0));
    }
}
