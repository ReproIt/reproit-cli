//! `datetime.datetime.now` and `utcnow` read the system clock in C, and the
//! type is immutable, so Python code cannot hook them. A subclass that stands
//! in for the type breaks a library that subclasses it with its own
//! metaclass (pydantic v1 does) and the type checks of real values. So the
//! method table entry of each one gets a new function, which calls the
//! Python hook (decision 367). `date.today` reads `time.time`, which the
//! Python hook of the clock replaces.
//!
//! Each entry is checked before the swap: its object type, its name, and its
//! flags. A runtime with another layout is left as it is, and the caller
//! marks the captures `incomplete`.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use pyo3::exceptions::PyRuntimeError;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};

/// `PyMethodDef`, which is part of the stable ABI.
#[repr(C)]
struct MethodDef {
    name: *const c_char,
    meth: *mut c_void,
    flags: c_int,
    doc: *const c_char,
}

/// The start of `PyCFunctionObject` in a `CPython` build with the GIL: the
/// object header, then the method entry.
#[repr(C)]
struct CFunction {
    refcnt: isize,
    kind: *mut c_void,
    entry: *mut MethodDef,
}

const METH_KEYWORDS: c_int = 0x2;
const METH_NOARGS: c_int = 0x4;
const METH_CLASS: c_int = 0x10;
const METH_FASTCALL: c_int = 0x80;

/// The Python hooks of `now` and `utcnow`.
static HOOKS: OnceLock<(Py<PyAny>, Py<PyAny>)> = OnceLock::new();

/// Gives `datetime.now` and `datetime.utcnow` to `now(cls, *args, **kwargs)`
/// and `utcnow(cls)`. Once for each process.
#[pyfunction]
fn hook_datetime(py: Python<'_>, now: Py<PyAny>, utcnow: Py<PyAny>) -> PyResult<()> {
    if HOOKS.set((now, utcnow)).is_err() {
        return Ok(());
    }
    let class = py.import("datetime")?.getattr("datetime")?;
    let fast = METH_FASTCALL | METH_KEYWORDS | METH_CLASS;
    let entries = [
        entry(&class, "now", fast, now_hook as *mut c_void)?,
        entry(
            &class,
            "utcnow",
            METH_NOARGS | METH_CLASS,
            utcnow_hook as *mut c_void,
        )?,
    ];
    // Both are checked before either changes.
    for (def, with) in entries {
        // SAFETY: `entry` checked that `def` is the live method entry, and
        // the GIL is held, so no call reads it now.
        unsafe { (*def).meth = with };
    }
    Ok(())
}

/// The method entry of `class.name`, when it has the given flags.
fn entry(
    class: &Bound<'_, PyAny>,
    name: &str,
    flags: c_int,
    with: *mut c_void,
) -> PyResult<(*mut MethodDef, *mut c_void)> {
    let method = class.getattr(name)?;
    let unexpected = || PyRuntimeError::new_err(format!("datetime.{name} is not a known C method"));
    if method.get_type().name()?.to_str()? != "builtin_function_or_method" {
        return Err(unexpected());
    }
    // SAFETY: a `builtin_function_or_method` is a `PyCFunctionObject`, whose
    // start `CFunction` mirrors. The checks below reject another layout.
    let def = unsafe { (*method.as_ptr().cast::<CFunction>()).entry };
    let same = !def.is_null()
        // SAFETY: `def` is not null, and a method entry has a C string name.
        && unsafe { CStr::from_ptr((*def).name) }.to_bytes() == name.as_bytes()
        // SAFETY: as above.
        && unsafe { (*def).flags } == flags;
    if !same {
        return Err(unexpected());
    }
    Ok((def, with))
}

/// `datetime.now` with `METH_FASTCALL | METH_KEYWORDS`.
unsafe extern "C" fn now_hook(
    class: *mut ffi::PyObject,
    args: *const *mut ffi::PyObject,
    count: ffi::Py_ssize_t,
    names: *mut ffi::PyObject,
) -> *mut ffi::PyObject {
    Python::attach(|py| {
        // SAFETY: CPython calls this with a borrowed class, `count`
        // positional arguments, then one value for each keyword name.
        let called = unsafe { now_call(py, class, args, count, names) };
        finish(py, called)
    })
}

/// SAFETY: the arguments of a `METH_FASTCALL | METH_KEYWORDS` call.
unsafe fn now_call(
    py: Python<'_>,
    class: *mut ffi::PyObject,
    args: *const *mut ffi::PyObject,
    count: ffi::Py_ssize_t,
    names: *mut ffi::PyObject,
) -> PyResult<Py<PyAny>> {
    let hook = &HOOKS
        .get()
        .ok_or_else(|| PyRuntimeError::new_err("no clock hook"))?
        .0;
    let names = (!names.is_null()).then(|| unsafe { Bound::from_borrowed_ptr(py, names) });
    let keyword_count = names.as_ref().map_or(Ok(0), PyAnyMethods::len)?;
    let total = usize::try_from(count).unwrap_or(0) + keyword_count;
    let values = if total == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(args, total) }
    };
    let value = |ptr: &*mut ffi::PyObject| unsafe { Bound::from_borrowed_ptr(py, *ptr) };
    let (positional, keyword) = values.split_at(total - keyword_count);
    let class = unsafe { Bound::from_borrowed_ptr(py, class) };
    let positional: Vec<_> = std::iter::once(class)
        .chain(positional.iter().map(value))
        .collect();
    let positional = PyTuple::new(py, positional)?;
    let keywords = PyDict::new(py);
    for (index, item) in keyword.iter().enumerate() {
        let name = names.as_ref().map(|n| n.get_item(index)).transpose()?;
        keywords.set_item(name, value(item))?;
    }
    hook.call(py, positional, Some(&keywords))
}

/// `datetime.utcnow` with `METH_NOARGS`.
unsafe extern "C" fn utcnow_hook(
    class: *mut ffi::PyObject,
    _unused: *mut ffi::PyObject,
) -> *mut ffi::PyObject {
    Python::attach(|py| {
        // SAFETY: CPython calls this with a borrowed class.
        let class = unsafe { Bound::from_borrowed_ptr(py, class) };
        let called = HOOKS
            .get()
            .ok_or_else(|| PyRuntimeError::new_err("no clock hook"));
        finish(py, called.and_then(|hooks| hooks.1.call1(py, (class,))))
    })
}

/// A new reference, or null with the Python error set.
fn finish(py: Python<'_>, called: PyResult<Py<PyAny>>) -> *mut ffi::PyObject {
    match called {
        Ok(value) => value.into_ptr(),
        Err(error) => {
            error.restore(py);
            std::ptr::null_mut()
        }
    }
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(hook_datetime, module)?)
}
