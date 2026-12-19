//! Calls to the modules of NAOqi from its own process, with no serialization at all.
//!
//! A module library NAOqi loads from its `autoload.ini` lives in the process of NAOqi. Its
//! services reach the other modules of NAOqi (`ALTextToSpeech`, `ALMotion`, `ALMemory`...)
//! through a [`Session`](crate::module::Session) like any client: each call is serialized,
//! written to a TCP socket on the loopback, read back by NAOqi's network thread, deserialized,
//! and its result travels back the same way. [`InProcess`] calls them in place instead.
//!
//! Each module of NAOqi is a C++ object of the process, and NAOqi gives it a libqi object whose
//! methods are the module's C++ member functions. [`LocalObject`] holds that object, and
//! [`LocalMethod`] one of its methods, found by name and parameter signature (once: keep it).
//! A call builds the arguments as the C++ types the method takes (`std::string`,
//! `std::vector<float>`: those of its signature), runs the method on the calling thread
//! (`GenericObject::metaCall`, `MetaCallType_Direct`), and reads the result where it lies, by
//! pointers to its storage, into the Rust type asked for ([`FromCppValue`]). No message, no
//! `ALValue`, no socket or thread.
//!
//! ```ignore
//! use qi::module::naoqi::InProcess;
//!
//! let naoqi = InProcess::get().expect("loaded by NAOqi");
//! let memory = naoqi.object("ALMemory")?;
//! let list = memory.method("getDataListName", "()", "[s]")?; // checked once
//! let keys: Vec<String> = memory.call_blocking(&list, &[])?;
//! ```
//!
//! [`InProcess::get`] gives a handle once NAOqi called `_createModule` with its broker, in a
//! library built with the feature `naoqi-in-process` against NAOqi's SDK (its libqi 2.1); `None`
//! elsewhere. The typed proxies of [`qi::proxy`](crate::proxy) use it as their in-process
//! transport, and check each method's signatures the first time they call it.
//!
//! The calls are blocking, as the module's methods are: [`LocalObject::call`] runs them on the
//! blocking threads of the Tokio runtime, [`LocalObject::call_blocking`] on the caller's thread
//! (never on the thread of the DCM).
//!
//! # Values
//!
//! The values cross the C boundary as a flat list of [`Node`](crate::proxy::nodes::Node)s, in pre-order: strings and
//! buffers are pointers and lengths, borrowed from the Rust arguments and from the C++ result.
//! [`ToCppValue`] writes them for an argument, [`FromCppValue`] reads a result: both are
//! implemented for qi's [`Value`] and for the plain Rust types (`bool`, integers, floats,
//! strings, `Vec`, `Option`, `BTreeMap`, tuples). A dynamic parameter (`m`: an `ALValue` in
//! NAOqi) gets a value of the kind of its node, converted by libqi as for any caller.

use crate::proxy::nodes::{FromCppValue, Nodes, Reader, ToCppValue};
use crate::{Error, Result};
use std::{ffi::c_void, sync::Arc};

/// The process of NAOqi, for calls to its modules in place. Cheap to copy.
#[derive(Clone, Copy, Debug)]
pub struct InProcess {
    _private: (),
}

impl InProcess {
    /// The process of NAOqi this library was loaded in, once `_createModule` attached its broker;
    /// `None` outside NAOqi, or without the feature `naoqi-in-process`.
    pub fn get() -> Option<Self> {
        bridge::attached().then_some(Self { _private: () })
    }

    /// The object of NAOqi's module `module`, if it lives in this process.
    pub fn object(&self, module: &str) -> Result<LocalObject> {
        bridge::module(module).map(|ptr| LocalObject {
            inner: Arc::new(ObjectPtr { ptr, name: module.to_owned() }),
        })
    }

    /// Whether NAOqi's module `module` lives in this process.
    pub fn is_local(&self, module: &str) -> bool {
        self.object(module).is_ok()
    }
}

struct ObjectPtr {
    ptr: *mut c_void,
    name: String,
}

// SAFETY: a libqi object is called from any thread (NAOqi's own network threads do); the
// pointer is freed once, when the last `LocalObject` goes.
unsafe impl Send for ObjectPtr {}
unsafe impl Sync for ObjectPtr {}

impl Drop for ObjectPtr {
    fn drop(&mut self) {
        // SAFETY: from `qi_rs_inproc_module`, freed once.
        unsafe { bridge::object_free(self.ptr) }
    }
}

/// The libqi object of a module of NAOqi, in this process. Cheap to clone.
#[derive(Clone)]
pub struct LocalObject {
    inner: Arc<ObjectPtr>,
}

impl std::fmt::Debug for LocalObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LocalObject({})", self.inner.name)
    }
}

/// A method of a [`LocalObject`], resolved by name and parameter signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalMethod {
    id: u32,
    name: String,
    params: String,
    ret: String,
}

impl LocalMethod {
    /// The signature of its parameters (`(ss)`).
    pub fn params(&self) -> &str {
        &self.params
    }

    /// The signature of its return value, as the module declares it (`[s]`).
    pub fn ret(&self) -> &str {
        &self.ret
    }
}

impl LocalObject {
    /// The name of the module.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The method `name` of parameters `params` (`(si)`), checked to return `ret` (`[s]`);
    /// `ret` empty takes whatever it returns. Resolve it once and keep it: this reads the
    /// object's meta-object.
    pub fn method(&self, name: &str, params: &str, ret: &str) -> Result<LocalMethod> {
        let (id, found) = bridge::method(self.inner.ptr, name, params)?;
        if !ret.is_empty() && found != ret {
            return Err(format!(
                "{}.{name}::{params} returns {found}, not {ret}",
                self.inner.name
            )
            .into());
        }
        Ok(LocalMethod { id, name: name.to_owned(), params: params.to_owned(), ret: found })
    }

    /// Calls `method` on this thread, which runs it.
    pub fn call_blocking<R: FromCppValue>(
        &self,
        method: &LocalMethod,
        args: &[&(dyn ToCppValue + Sync)],
    ) -> Result<R> {
        let mut nodes = Nodes::new();
        for arg in args {
            arg.to_cpp(&mut nodes)?;
        }
        let result = bridge::call(self.inner.ptr, method, nodes.as_slice(), args.len())
            .map_err(|err| self.error(method, err))?;
        let mut reader = Reader::new(result.nodes());
        R::from_cpp(&mut reader).map_err(|err| {
            Error::from(format!("{}.{} returned {err}", self.inner.name, method.name))
        })
    }

    /// Calls `method` on the blocking threads of the Tokio runtime: the arguments are written
    /// here (their bytes copied once), the call and the reading of the result run there.
    pub async fn call<R>(&self, method: &LocalMethod, args: &[&(dyn ToCppValue + Sync)]) -> Result<R>
    where
        R: FromCppValue + Send + 'static,
    {
        // The nodes borrow `args`, and are not `Send`: their bytes are copied before the await.
        let prepared = {
            let mut nodes = Nodes::new();
            for arg in args {
                arg.to_cpp(&mut nodes)?;
            }
            nodes.into_owned()
        };
        let (object, method, count) = (self.clone(), method.clone(), args.len());
        tokio::task::spawn_blocking(move || {
            let nodes = prepared.nodes();
            let result = bridge::call(object.inner.ptr, &method, &nodes, count)
                .map_err(|err| object.error(&method, err))?;
            let mut reader = Reader::new(result.nodes());
            R::from_cpp(&mut reader).map_err(|err| {
                Error::from(format!("{}.{} returned {err}", object.inner.name, method.name))
            })
        })
        .await
        .map_err(|err| Error::from(format!("the call panicked: {err}")))?
    }

    fn error(&self, method: &LocalMethod, err: String) -> Error {
        Error::from(format!("{}.{}::{} failed: {err}", self.inner.name, method.name, method.params))
    }
}

// --- The bridge ---

#[cfg(feature = "naoqi-in-process")]
mod bridge {
    use super::LocalMethod;
    use crate::module::naoqi::{c_string, ErrorBuffer};
    use crate::proxy::nodes::Node;
    use crate::Result;
    use std::ffi::{c_char, c_int, c_void};

    unsafe extern "C" {
        fn qi_rs_naoqi_broker() -> *mut c_void;
        fn qi_rs_naoqi_broker_release(broker: *mut c_void);
        fn qi_rs_inproc_module(name: *const c_char, error: *mut c_char, len: usize) -> *mut c_void;
        fn qi_rs_inproc_object_free(object: *mut c_void);
        fn qi_rs_inproc_method(
            object: *mut c_void,
            name: *const c_char,
            params: *const c_char,
            ret: *mut c_char,
            ret_len: usize,
            error: *mut c_char,
            error_len: usize,
        ) -> i64;
        fn qi_rs_inproc_call(
            object: *mut c_void,
            id: u32,
            params: *const c_char,
            args: *const Node,
            nodes: usize,
            count: usize,
            result: *mut *mut c_void,
            error: *mut c_char,
            error_len: usize,
        ) -> c_int;
        fn qi_rs_inproc_result_nodes(result: *mut c_void, nodes: *mut *const Node) -> usize;
        fn qi_rs_inproc_result_free(result: *mut c_void);
    }

    pub(super) fn attached() -> bool {
        // SAFETY: no precondition; the copy is released at once.
        unsafe {
            let broker = qi_rs_naoqi_broker();
            if broker.is_null() {
                return false;
            }
            qi_rs_naoqi_broker_release(broker);
            true
        }
    }

    pub(super) fn module(name: &str) -> Result<*mut c_void> {
        let name_c = c_string(name)?;
        let mut error = ErrorBuffer::new();
        // SAFETY: a C string and an error buffer of its length.
        let ptr = unsafe { qi_rs_inproc_module(name_c.as_ptr(), error.ptr(), error.len()) };
        if ptr.is_null() {
            return Err(error.text().into());
        }
        Ok(ptr)
    }

    pub(super) unsafe fn object_free(object: *mut c_void) {
        unsafe { qi_rs_inproc_object_free(object) }
    }

    pub(super) fn method(object: *mut c_void, name: &str, params: &str) -> Result<(u32, String)> {
        let (name_c, params_c) = (c_string(name)?, c_string(params)?);
        let mut ret = ErrorBuffer::new();
        let mut error = ErrorBuffer::new();
        // SAFETY: a live object, C strings, and buffers of their lengths.
        let id = unsafe {
            qi_rs_inproc_method(
                object,
                name_c.as_ptr(),
                params_c.as_ptr(),
                ret.ptr(),
                ret.len(),
                error.ptr(),
                error.len(),
            )
        };
        if id < 0 {
            return Err(error.text().into());
        }
        Ok((id as u32, ret.text()))
    }

    /// The result of a call, freed when dropped.
    pub(super) struct CallResult(*mut c_void);

    impl CallResult {
        pub(super) fn nodes(&self) -> &[Node] {
            let mut nodes: *const Node = std::ptr::null();
            // SAFETY: a live result; its nodes live as long as it does.
            let len = unsafe { qi_rs_inproc_result_nodes(self.0, &mut nodes) };
            if nodes.is_null() {
                &[]
            } else {
                unsafe { std::slice::from_raw_parts(nodes, len) }
            }
        }
    }

    impl Drop for CallResult {
        fn drop(&mut self) {
            // SAFETY: from `qi_rs_inproc_call`, freed once.
            unsafe { qi_rs_inproc_result_free(self.0) }
        }
    }

    pub(super) fn call(
        object: *mut c_void,
        method: &LocalMethod,
        args: &[Node],
        count: usize,
    ) -> std::result::Result<CallResult, String> {
        let params = c_string(&method.params).map_err(|e| e.to_string())?;
        let mut result: *mut c_void = std::ptr::null_mut();
        let mut error = ErrorBuffer::new();
        // SAFETY: a live object; nodes whose pointers are alive for the call.
        let status = unsafe {
            qi_rs_inproc_call(
                object,
                method.id,
                params.as_ptr(),
                args.as_ptr(),
                args.len(),
                count,
                &mut result,
                error.ptr(),
                error.len(),
            )
        };
        if status != 0 {
            return Err(error.text());
        }
        Ok(CallResult(result))
    }
}

/// Without the feature `naoqi-in-process`: never attached.
#[cfg(not(feature = "naoqi-in-process"))]
mod bridge {
    use super::LocalMethod;
    use crate::proxy::nodes::Node;
    use crate::Result;
    use std::ffi::c_void;

    const ABSENT: &str = "calls in place need the feature `naoqi-in-process`";

    pub(super) fn attached() -> bool {
        false
    }
    pub(super) fn module(_: &str) -> Result<*mut c_void> {
        Err(ABSENT.into())
    }
    pub(super) unsafe fn object_free(_: *mut c_void) {}
    pub(super) fn method(_: *mut c_void, _: &str, _: &str) -> Result<(u32, String)> {
        Err(ABSENT.into())
    }
    pub(super) struct CallResult;
    impl CallResult {
        pub(super) fn nodes(&self) -> &[Node] {
            &[]
        }
    }
    pub(super) fn call(
        _: *mut c_void,
        _: &LocalMethod,
        _: &[Node],
        _: usize,
    ) -> std::result::Result<CallResult, String> {
        Err(ABSENT.into())
    }
}

/// Attaches NAOqi's broker (`_createModule`): `InProcess::get` gives a handle from then on.
#[cfg(feature = "module-naoqi")]
pub(crate) fn attach(broker: *mut c_void) {
    unsafe extern "C" {
        fn qi_rs_naoqi_attach(broker: *mut c_void);
    }
    // SAFETY: the broker is the argument of `_createModule`, a `boost::shared_ptr<ALBroker>`.
    unsafe { qi_rs_naoqi_attach(broker) }
}

#[cfg(not(feature = "module-naoqi"))]
pub(crate) fn attach(_broker: *mut c_void) {}

/// Detaches it (`_closeModule`): later calls fail.
#[cfg(feature = "module-naoqi")]
pub(crate) fn detach() {
    unsafe extern "C" {
        fn qi_rs_naoqi_detach();
    }
    // SAFETY: no precondition.
    unsafe { qi_rs_naoqi_detach() }
}

#[cfg(not(feature = "module-naoqi"))]
pub(crate) fn detach() {}
