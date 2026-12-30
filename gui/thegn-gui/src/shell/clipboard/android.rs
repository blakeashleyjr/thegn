//! The Android system clipboard (`ClipboardManager`) over JNI.
//!
//! Seven framework calls do not justify a direct JNI crate dependency, so this
//! calls the JNI function table itself. The slot numbers are the ones the JNI
//! specification fixes for `JNINativeInterface` and `JNIInvokeInterface`; they
//! never change between Android versions. The window insets (`super::super::insets`)
//! use the same calls.

use std::ffi::{CStr, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

/// `jobject` and its subtypes.
pub(in crate::shell) type Object = *mut c_void;
/// `jmethodID`.
type Method = *mut c_void;
/// `JNIEnv *` and `JavaVM *`: a pointer to a pointer to a function table.
pub(in crate::shell) type Interface = *mut *const *const c_void;
/// `Call[Static]ObjectMethodA`; the second argument is the object or class.
type CallObject = unsafe extern "system" fn(Interface, Object, Method, *const Value) -> Object;
/// `Call[Static]IntMethodA`; the second argument is the object or class.
type CallInt = unsafe extern "system" fn(Interface, Object, Method, *const Value) -> i32;

/// `jvalue`: one call argument.
#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::shell) union Value {
    pub(in crate::shell) int: i32,
    pub(in crate::shell) object: Object,
    /// Gives the union its specified 8 bytes on 32-bit targets too.
    _long: i64,
}

// `JNIInvokeInterface` slots.
const ATTACH_CURRENT_THREAD: usize = 4;
const DETACH_CURRENT_THREAD: usize = 5;
const GET_ENV: usize = 6;

// `JNINativeInterface` slots.
const FIND_CLASS: usize = 6;
const EXCEPTION_CLEAR: usize = 17;
const PUSH_LOCAL_FRAME: usize = 19;
const POP_LOCAL_FRAME: usize = 20;
const NEW_GLOBAL_REF: usize = 21;
const GET_OBJECT_CLASS: usize = 31;
const GET_METHOD_ID: usize = 33;
const CALL_OBJECT_METHOD_A: usize = 36;
const CALL_INT_METHOD_A: usize = 51;
const CALL_VOID_METHOD_A: usize = 63;
const GET_FIELD_ID: usize = 94;
const GET_INT_FIELD: usize = 100;
const GET_STATIC_METHOD_ID: usize = 113;
const CALL_STATIC_OBJECT_METHOD_A: usize = 116;
const CALL_STATIC_INT_METHOD_A: usize = 131;
const NEW_STRING: usize = 163;
const GET_STRING_LENGTH: usize = 164;
const GET_STRING_REGION: usize = 220;
const EXCEPTION_CHECK: usize = 228;

const JNI_OK: i32 = 0;
const JNI_VERSION_1_6: i32 = 0x0001_0006;

/// The process-wide Java VM and application context.
struct Context {
    vm: Interface,
    /// A global reference, kept for the life of the process.
    app: Object,
}

// SAFETY: a `JavaVM` pointer and a JNI global reference are both valid on
// every thread for as long as the process (and here, the reference) lives.
unsafe impl Send for Context {}
// SAFETY: as above; neither is mutated through this struct.
unsafe impl Sync for Context {}

static CONTEXT: OnceLock<Context> = OnceLock::new();

/// Remember the application context behind the platform's activity. Call it
/// from `android_main`, while `activity` is alive. Later calls (a recreated
/// activity in the same process) keep the first context, which outlives both.
pub fn init(vm: *mut c_void, activity: *mut c_void) -> Result<(), String> {
    if CONTEXT.get().is_some() {
        return Ok(());
    }
    if vm.is_null() || activity.is_null() {
        return Err("no Java activity".into());
    }
    let vm: Interface = vm.cast();
    let app = with_env(vm, |env| {
        let app = env.call_object(
            activity,
            c"getApplicationContext",
            c"()Landroid/content/Context;",
            &[],
        )?;
        let app = env.new_global_ref(app);
        if app.is_null() {
            return Err("no application context".into());
        }
        Ok(app)
    })?;
    // Only `android_main` calls this, so the slot is still empty.
    CONTEXT.get_or_init(|| Context { vm, app });
    Ok(())
}

/// The system clipboard, with the interface the worker expects.
pub struct Board(&'static Context);

impl Board {
    /// The clipboard, once [`init`] has succeeded.
    pub fn new() -> Result<Self, String> {
        CONTEXT
            .get()
            .map(Self)
            .ok_or_else(|| "clipboard unavailable".into())
    }

    /// The clipboard's first item as text.
    pub fn get_text(&mut self) -> Result<String, String> {
        let app = self.0.app;
        with_env(self.0.vm, |env| {
            let manager = env.clipboard_manager(app)?;
            let clip = env.call_object(
                manager,
                c"getPrimaryClip",
                c"()Landroid/content/ClipData;",
                &[],
            )?;
            if clip.is_null() {
                return Err("the clipboard is empty".into());
            }
            let item = env.call_object(
                clip,
                c"getItemAt",
                c"(I)Landroid/content/ClipData$Item;",
                &[Value { int: 0 }],
            )?;
            let chars = env.call_object(
                item,
                c"coerceToText",
                c"(Landroid/content/Context;)Ljava/lang/CharSequence;",
                &[Value { object: app }],
            )?;
            if chars.is_null() {
                return Err("the clipboard did not hold text".into());
            }
            let string = env.call_object(chars, c"toString", c"()Ljava/lang/String;", &[])?;
            env.read_string(string)
        })
    }

    /// Replace the clipboard with plain text.
    pub fn set_text(&mut self, text: String) -> Result<(), String> {
        let app = self.0.app;
        with_env(self.0.vm, |env| {
            let manager = env.clipboard_manager(app)?;
            let label = env.new_string("thegn")?;
            let text = env.new_string(&text)?;
            let clip = env.call_static_object(
                c"android/content/ClipData",
                c"newPlainText",
                c"(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;",
                &[Value { object: label }, Value { object: text }],
            )?;
            env.call_void(
                manager,
                c"setPrimaryClip",
                c"(Landroid/content/ClipData;)V",
                &[Value { object: clip }],
            )
        })
    }
}

/// Run `f` with this thread's JNI environment: the thread is attached for the
/// call when it is not already, and local references die with the call.
pub(in crate::shell) fn with_env<T>(
    vm: Interface,
    f: impl FnOnce(Env) -> Result<T, String>,
) -> Result<T, String> {
    let mut env: Interface = null_mut();
    // SAFETY: `vm` is the process's live `JavaVM`; the slots and signatures are
    // the JNI specification's, and `env` is a valid out-pointer.
    let attached = unsafe {
        let get_env: unsafe extern "system" fn(Interface, *mut Interface, i32) -> i32 =
            std::mem::transmute(slot(vm, GET_ENV));
        if get_env(vm, &mut env, JNI_VERSION_1_6) == JNI_OK {
            false
        } else {
            let attach: unsafe extern "system" fn(Interface, *mut Interface, *mut c_void) -> i32 =
                std::mem::transmute(slot(vm, ATTACH_CURRENT_THREAD));
            if attach(vm, &mut env, null_mut()) != JNI_OK {
                return Err("could not attach to the Java VM".into());
            }
            true
        }
    };
    let env = Env(env);
    let result = env.push_frame().and_then(|()| {
        let result = f(env);
        env.pop_frame();
        result
    });
    if attached {
        // SAFETY: this call attached the thread, and its frame is popped.
        unsafe {
            let detach: unsafe extern "system" fn(Interface) -> i32 =
                std::mem::transmute(slot(vm, DETACH_CURRENT_THREAD));
            detach(vm);
        }
    }
    result
}

/// Entry `index` of a JNI function table.
///
/// # Safety
/// `interface` must be a live `JNIEnv *` or `JavaVM *` and `index` one of its
/// table's slots.
unsafe fn slot(interface: Interface, index: usize) -> *const c_void {
    // SAFETY: guaranteed by the caller.
    unsafe { *(*interface).add(index) }
}

/// The current thread's `JNIEnv`. Only [`with_env`] makes one, for its own
/// thread and duration. Every method that can throw clears the exception and
/// returns an error, so none is ever pending on entry.
#[derive(Clone, Copy)]
pub(in crate::shell) struct Env(Interface);

impl Env {
    /// An error naming `what` when the last call threw.
    fn check(self, what: &CStr) -> Result<(), String> {
        // SAFETY: `self` is this thread's live environment.
        let thrown = unsafe {
            let check: unsafe extern "system" fn(Interface) -> u8 =
                std::mem::transmute(slot(self.0, EXCEPTION_CHECK));
            check(self.0) != 0
        };
        if !thrown {
            return Ok(());
        }
        // SAFETY: as above.
        unsafe {
            let clear: unsafe extern "system" fn(Interface) =
                std::mem::transmute(slot(self.0, EXCEPTION_CLEAR));
            clear(self.0);
        }
        Err(format!("{} failed", what.to_string_lossy()))
    }

    fn push_frame(self) -> Result<(), String> {
        // SAFETY: `self` is this thread's live environment.
        let status = unsafe {
            let push: unsafe extern "system" fn(Interface, i32) -> i32 =
                std::mem::transmute(slot(self.0, PUSH_LOCAL_FRAME));
            push(self.0, 16)
        };
        self.check(c"PushLocalFrame")?;
        if status == JNI_OK {
            Ok(())
        } else {
            Err("out of Java references".into())
        }
    }

    fn pop_frame(self) {
        // SAFETY: pairs with the `push_frame` in `with_env`.
        unsafe {
            let pop: unsafe extern "system" fn(Interface, Object) -> Object =
                std::mem::transmute(slot(self.0, POP_LOCAL_FRAME));
            pop(self.0, null_mut());
        }
    }

    fn new_global_ref(self, object: Object) -> Object {
        // SAFETY: `object` is null or a live reference; null yields null.
        unsafe {
            let new: unsafe extern "system" fn(Interface, Object) -> Object =
                std::mem::transmute(slot(self.0, NEW_GLOBAL_REF));
            new(self.0, object)
        }
    }

    /// The method `name` of `class`, looked up through table entry `lookup`.
    fn method(
        self,
        lookup: usize,
        class: Object,
        name: &CStr,
        signature: &CStr,
    ) -> Result<Method, String> {
        // SAFETY: `class` is a live class reference and both strings are
        // NUL-terminated; both lookups share this signature.
        let method = unsafe {
            let get: unsafe extern "system" fn(
                Interface,
                Object,
                *const std::ffi::c_char,
                *const std::ffi::c_char,
            ) -> Method = std::mem::transmute(slot(self.0, lookup));
            get(self.0, class, name.as_ptr(), signature.as_ptr())
        };
        self.check(name)?;
        Ok(method)
    }

    /// The class of `object`, which is wanted for its member `name`.
    fn class_of(self, object: Object, name: &CStr) -> Result<Object, String> {
        if object.is_null() {
            return Err(format!("{}: null object", name.to_string_lossy()));
        }
        // SAFETY: `object` is a live, non-null reference.
        Ok(unsafe {
            let get: unsafe extern "system" fn(Interface, Object) -> Object =
                std::mem::transmute(slot(self.0, GET_OBJECT_CLASS));
            get(self.0, object)
        })
    }

    /// The instance method `name` of `object`'s class.
    fn method_of(self, object: Object, name: &CStr, signature: &CStr) -> Result<Method, String> {
        let class = self.class_of(object, name)?;
        self.method(GET_METHOD_ID, class, name, signature)
    }

    /// Call an instance method that returns an object. `args` must match
    /// `signature`.
    pub(in crate::shell) fn call_object(
        self,
        object: Object,
        name: &CStr,
        signature: &CStr,
        args: &[Value],
    ) -> Result<Object, String> {
        let method = self.method_of(object, name, signature)?;
        // SAFETY: `method` belongs to `object`'s class and `args` matches it.
        let result = unsafe {
            let call: CallObject = std::mem::transmute(slot(self.0, CALL_OBJECT_METHOD_A));
            call(self.0, object, method, args.as_ptr())
        };
        self.check(name)?;
        Ok(result)
    }

    /// Call an instance method that returns nothing. `args` must match
    /// `signature`.
    fn call_void(
        self,
        object: Object,
        name: &CStr,
        signature: &CStr,
        args: &[Value],
    ) -> Result<(), String> {
        let method = self.method_of(object, name, signature)?;
        // SAFETY: `method` belongs to `object`'s class and `args` matches it.
        unsafe {
            let call: unsafe extern "system" fn(Interface, Object, Method, *const Value) =
                std::mem::transmute(slot(self.0, CALL_VOID_METHOD_A));
            call(self.0, object, method, args.as_ptr());
        }
        self.check(name)
    }

    /// Call an instance method that takes nothing and returns an `int`.
    pub(in crate::shell) fn call_int(self, object: Object, name: &CStr) -> Result<i32, String> {
        let method = self.method_of(object, name, c"()I")?;
        // SAFETY: `method` belongs to `object`'s class and takes no arguments.
        let result = unsafe {
            let call: CallInt = std::mem::transmute(slot(self.0, CALL_INT_METHOD_A));
            call(self.0, object, method, std::ptr::null())
        };
        self.check(name)?;
        Ok(result)
    }

    /// Call a static method of a framework class that takes nothing and
    /// returns an `int`.
    pub(in crate::shell) fn call_static_int(
        self,
        class: &CStr,
        name: &CStr,
    ) -> Result<i32, String> {
        let found = self.find_class(class)?;
        let method = self.method(GET_STATIC_METHOD_ID, found, name, c"()I")?;
        // SAFETY: `method` is a static method of `found` without arguments.
        let result = unsafe {
            let call: CallInt = std::mem::transmute(slot(self.0, CALL_STATIC_INT_METHOD_A));
            call(self.0, found, method, std::ptr::null())
        };
        self.check(name)?;
        Ok(result)
    }

    /// Read an instance field of type `int`.
    pub(in crate::shell) fn int_field(self, object: Object, name: &CStr) -> Result<i32, String> {
        let class = self.class_of(object, name)?;
        // `GetFieldID` has the signature of the method lookups.
        let field = self.method(GET_FIELD_ID, class, name, c"I")?;
        // SAFETY: `field` is an `int` field of `object`'s class.
        Ok(unsafe {
            let get: unsafe extern "system" fn(Interface, Object, Method) -> i32 =
                std::mem::transmute(slot(self.0, GET_INT_FIELD));
            get(self.0, object, field)
        })
    }

    fn find_class(self, class: &CStr) -> Result<Object, String> {
        // SAFETY: `class` is a NUL-terminated class name.
        let found = unsafe {
            let find: unsafe extern "system" fn(Interface, *const std::ffi::c_char) -> Object =
                std::mem::transmute(slot(self.0, FIND_CLASS));
            find(self.0, class.as_ptr())
        };
        self.check(class)?;
        Ok(found)
    }

    /// Call a static method of a framework class that returns an object.
    /// `args` must match `signature`.
    fn call_static_object(
        self,
        class: &CStr,
        name: &CStr,
        signature: &CStr,
        args: &[Value],
    ) -> Result<Object, String> {
        let found = self.find_class(class)?;
        let method = self.method(GET_STATIC_METHOD_ID, found, name, signature)?;
        // SAFETY: `method` is a static method of `found` and `args` matches it.
        let result = unsafe {
            let call: CallObject = std::mem::transmute(slot(self.0, CALL_STATIC_OBJECT_METHOD_A));
            call(self.0, found, method, args.as_ptr())
        };
        self.check(name)?;
        Ok(result)
    }

    /// The `ClipboardManager` service of context `app`.
    fn clipboard_manager(self, app: Object) -> Result<Object, String> {
        let service = self.new_string("clipboard")?;
        self.call_object(
            app,
            c"getSystemService",
            c"(Ljava/lang/String;)Ljava/lang/Object;",
            &[Value { object: service }],
        )
    }

    fn new_string(self, text: &str) -> Result<Object, String> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let len = i32::try_from(units.len()).map_err(|_| "the text is too long")?;
        // SAFETY: `units` holds `len` UTF-16 units, copied by the call.
        let string = unsafe {
            let new: unsafe extern "system" fn(Interface, *const u16, i32) -> Object =
                std::mem::transmute(slot(self.0, NEW_STRING));
            new(self.0, units.as_ptr(), len)
        };
        self.check(c"NewString")?;
        Ok(string)
    }

    /// Copy a `java.lang.String` out. An unpaired surrogate is replaced.
    fn read_string(self, string: Object) -> Result<String, String> {
        if string.is_null() {
            return Err("the clipboard did not hold text".into());
        }
        // SAFETY: `string` is a live `java.lang.String`.
        let len = unsafe {
            let length: unsafe extern "system" fn(Interface, Object) -> i32 =
                std::mem::transmute(slot(self.0, GET_STRING_LENGTH));
            length(self.0, string)
        };
        let mut units = vec![0u16; usize::try_from(len).unwrap_or(0)];
        // SAFETY: `units` has room for the `len` units being copied.
        unsafe {
            let region: unsafe extern "system" fn(Interface, Object, i32, i32, *mut u16) =
                std::mem::transmute(slot(self.0, GET_STRING_REGION));
            region(self.0, string, 0, len, units.as_mut_ptr());
        }
        self.check(c"GetStringRegion")?;
        Ok(String::from_utf16_lossy(&units))
    }
}
