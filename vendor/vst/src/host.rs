//! Host specific structures.

use num_enum::{IntoPrimitive, TryFromPrimitive};
use num_traits::Float;

use libloading::Library;
use std::any::TypeId;
use std::cell::UnsafeCell;
use std::convert::TryFrom;
use std::error::Error;
use std::ffi::CString;
use std::os::raw::c_void;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
    Arc, Mutex, RwLock,
};
use std::{fmt, ptr, slice};

use crate::{
    api::{self, consts::*, AEffect, PluginFlags, PluginMain, Supported, TimeInfo},
    buffer::AudioBuffer,
    channels::ChannelInfo,
    editor::{Editor, Rect},
    interfaces,
    plugin::{self, Category, HostCallback, Info, Plugin, PluginParameters},
};

#[repr(i32)]
#[derive(Clone, Copy, Debug, TryFromPrimitive, IntoPrimitive)]
#[doc(hidden)]
pub enum OpCode {
    /// [index]: parameter index
    /// [opt]: parameter value
    Automate = 0,
    /// [return]: host vst version (e.g. 2400 for VST 2.4)
    Version,
    /// [return]: current plugin ID (useful for shell plugins to figure out which plugin to load in
    ///           `VSTPluginMain()`).
    CurrentId,
    /// No arguments. Give idle time to Host application, e.g. if plug-in editor is doing mouse
    /// tracking in a modal loop.
    Idle,
    /// Deprecated.
    _PinConnected = 4,

    /// Deprecated.
    _WantMidi = 6, // Not a typo
    /// [value]: request mask. see `VstTimeInfoFlags`
    /// [return]: `VstTimeInfo` pointer or null if not supported.
    GetTime,
    /// Inform host that the plugin has MIDI events ready to be processed. Should be called at the
    /// end of `Plugin::process`.
    /// [ptr]: `VstEvents*` the events to be processed.
    /// [return]: 1 if supported and processed OK.
    ProcessEvents,
    /// Deprecated.
    _SetTime,
    /// Deprecated.
    _TempoAt,
    /// Deprecated.
    _GetNumAutomatableParameters,
    /// Deprecated.
    _GetParameterQuantization,

    /// Notifies the host that the input/output setup has changed. This can allow the host to check
    /// numInputs/numOutputs or call `getSpeakerArrangement()`.
    /// [return]: 1 if supported.
    IOChanged,

    /// Deprecated.
    _NeedIdle,

    /// Request the host to resize the plugin window.
    /// [index]: new width.
    /// [value]: new height.
    SizeWindow,
    /// [return]: the current sample rate.
    GetSampleRate,
    /// [return]: the current block size.
    GetBlockSize,
    /// [return]: the input latency in samples.
    GetInputLatency,
    /// [return]: the output latency in samples.
    GetOutputLatency,

    /// Deprecated.
    _GetPreviousPlug,
    /// Deprecated.
    _GetNextPlug,
    /// Deprecated.
    _WillReplaceOrAccumulate,

    /// [return]: the current process level, see `VstProcessLevels`
    GetCurrentProcessLevel,
    /// [return]: the current automation state, see `VstAutomationStates`
    GetAutomationState,

    /// The plugin is ready to begin offline processing.
    /// [index]: number of new audio files.
    /// [value]: number of audio files.
    /// [ptr]: `AudioFile*` the host audio files. Flags can be updated from plugin.
    OfflineStart,
    /// Called by the plugin to read data.
    /// [index]: (bool)
    ///    VST offline processing allows a plugin to overwrite existing files. If this value is
    ///    true then the host will read the original file's samples, but if it is false it will
    ///    read the samples which the plugin has written via `OfflineWrite`
    /// [value]: see `OfflineOption`
    /// [ptr]: `OfflineTask*` describing the task.
    /// [return]: 1 on success
    OfflineRead,
    /// Called by the plugin to write data.
    /// [value]: see `OfflineOption`
    /// [ptr]: `OfflineTask*` describing the task.
    OfflineWrite,
    /// Unknown. Used in offline processing.
    OfflineGetCurrentPass,
    /// Unknown. Used in offline processing.
    OfflineGetCurrentMetaPass,

    /// Deprecated.
    _SetOutputSampleRate,
    /// Deprecated.
    _GetOutputSpeakerArrangement,

    /// Get the vendor string.
    /// [ptr]: `char*` for vendor string, limited to `MAX_VENDOR_STR_LEN`.
    GetVendorString,
    /// Get the product string.
    /// [ptr]: `char*` for vendor string, limited to `MAX_PRODUCT_STR_LEN`.
    GetProductString,
    /// [return]: vendor-specific version
    GetVendorVersion,
    /// Vendor specific handling.
    VendorSpecific,

    /// Deprecated.
    _SetIcon,

    /// Check if the host supports a feature.
    /// [ptr]: `char*` can do string
    /// [return]: 1 if supported
    CanDo,
    /// Get the language of the host.
    /// [return]: `VstHostLanguage`
    GetLanguage,

    /// Deprecated.
    _OpenWindow,
    /// Deprecated.
    _CloseWindow,

    /// Get the current directory.
    /// [return]: `FSSpec` on OS X, `char*` otherwise
    GetDirectory,
    /// Tell the host that the plugin's parameters have changed, refresh the UI.
    ///
    /// No arguments.
    UpdateDisplay,
    /// Tell the host that if needed, it should record automation data for a control.
    ///
    /// Typically called when the plugin editor begins changing a control.
    ///
    /// [index]: index of the control.
    /// [return]: true on success.
    BeginEdit,
    /// A control is no longer being changed.
    ///
    /// Typically called after the plugin editor is done.
    ///
    /// [index]: index of the control.
    /// [return]: true on success.
    EndEdit,
    /// Open the host file selector.
    /// [ptr]: `VstFileSelect*`
    /// [return]: true on success.
    OpenFileSelector,
    /// Close the host file selector.
    /// [ptr]: `VstFileSelect*`
    /// [return]: true on success.
    CloseFileSelector,

    /// Deprecated.
    _EditFile,
    /// Deprecated.
    /// [ptr]: char[2048] or sizeof (FSSpec).
    /// [return]: 1 if supported.
    _GetChunkFile,
    /// Deprecated.
    _GetInputSpeakerArrangement,
}

const MAX_HOST_CHUNK_BYTES: usize = 256 * 1024 * 1024;
const VST2_HOST_STRING_BUFFER_LEN: usize = 256;

/// Implemented by all VST hosts.
#[allow(unused_variables)]
pub trait Host: Send + Sync {
    /// Automate a parameter; the value has been changed.
    fn automate(&self, index: i32, value: f32) {}

    /// Signal that automation of a parameter started (the knob has been touched / mouse button down).
    fn begin_edit(&self, index: i32) {}

    /// Signal that automation of a parameter ended (the knob is no longer been touched / mouse button up).
    fn end_edit(&self, index: i32) {}

    /// Get the plugin ID of the currently loading plugin.
    ///
    /// This is only useful for shell plugins where this value will change the plugin returned.
    /// `TODO: implement shell plugins`
    fn get_plugin_id(&self) -> i32 {
        // TODO: Handle this properly
        0
    }

    /// An idle call.
    ///
    /// This is useful when the plugin is doing something such as mouse tracking in the UI.
    fn idle(&self) {}

    /// Get vendor and product information.
    ///
    /// Returns a tuple in the form of `(version, vendor_name, product_name)`.
    fn get_info(&self) -> (isize, String, String) {
        (1, "vendor string".to_owned(), "product string".to_owned())
    }

    /// Handle incoming events from the plugin.
    fn process_events(&self, events: &api::Events) {}

    /// Get time information.
    fn get_time_info(&self, mask: i32) -> Option<TimeInfo> {
        None
    }

    /// Get block size.
    fn get_block_size(&self) -> isize {
        0
    }

    /// Return the active sample rate in Hz.
    fn get_sample_rate(&self) -> isize {
        0
    }
    /// Return the host input latency in samples.
    fn get_input_latency(&self) -> isize {
        0
    }
    /// Return the host output latency in samples.
    fn get_output_latency(&self) -> isize {
        0
    }
    /// Return the thread/process level of the current callback.
    fn get_current_process_level(&self) -> isize {
        api::ProcessLevel::Unknown as isize
    }
    /// Return the host automation read/write state.
    fn get_automation_state(&self) -> isize {
        0
    }
    /// Handle a plug-in request to rebuild its I/O configuration.
    fn io_changed(&self) -> bool {
        false
    }
    /// Report whether the host implements a named VST2 capability.
    fn can_do(&self, _capability: &str) -> Supported {
        Supported::No
    }

    /// Refresh UI after the plugin's parameters changed.
    ///
    /// Note: some hosts will call some `PluginParameters` methods from within the `update_display`
    /// call, including `get_parameter`, `get_parameter_label`, `get_parameter_name`
    /// and `get_parameter_text`.
    fn update_display(&self) {}

    /// Ask the host to resize the native editor client area.
    fn size_window(&self, width: i32, height: i32) -> bool {
        false
    }
}

/// All possible errors that can occur when loading a VST plugin.
#[derive(Debug)]
pub enum PluginLoadError {
    /// Could not load given path.
    InvalidPath,

    /// Given path is not a VST plugin.
    NotAPlugin,

    /// Failed to create an instance of this plugin.
    ///
    /// This can happen for many reasons, such as if the plugin requires a different version of
    /// the VST API to be used, or due to improper licensing.
    InstanceFailed,

    /// The API version which the plugin used is not supported by this library.
    InvalidApiVersion,
}

impl fmt::Display for PluginLoadError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use self::PluginLoadError::*;
        let description = match self {
            InvalidPath => "Could not open the requested path",
            NotAPlugin => "The given path does not contain a VST2.4 compatible library",
            InstanceFailed => "Failed to create a plugin instance",
            InvalidApiVersion => "The plugin API version is not compatible with this library",
        };
        write!(f, "{}", description)
    }
}

impl Error for PluginLoadError {}

/// Wrapper for an externally loaded VST plugin.
///
/// The only functionality this struct provides is loading plugins, which can be done via the
/// [`load`](#method.load) method.
pub struct PluginLoader<T: Host> {
    main: PluginMain,
    lib: Arc<Library>,
    host: Arc<T>,
}

/// An instance of an externally loaded VST plugin.
#[allow(dead_code)] // To keep `lib` around.
pub struct PluginInstance {
    params: Arc<PluginParametersInstance>,
    lib: Arc<Library>,
    info: Info,
    editor_claimed: Arc<AtomicBool>,
    editor_open: Arc<AtomicBool>,
    has_editor: bool,
    processing: bool,
    resumed: bool,
    host_dropper: unsafe fn(isize),
}

struct PluginParametersInstance {
    effect: UnsafeCell<*mut AEffect>,
    closing: AtomicBool,
    in_flight: AtomicUsize,
}

struct ActiveCallGuard<'a> {
    params: &'a PluginParametersInstance,
}

impl Drop for ActiveCallGuard<'_> {
    fn drop(&mut self) {
        self.params.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PluginParametersInstance {
    fn new(effect: *mut AEffect) -> Self {
        Self {
            effect: UnsafeCell::new(effect),
            closing: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
        }
    }

    fn enter_call(&self) -> Option<ActiveCallGuard<'_>> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        if self.closing.load(Ordering::SeqCst) {
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ActiveCallGuard { params: self })
    }

    fn begin_shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        while self.in_flight.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
    }

    fn dispatch_unchecked(
        &self,
        opcode: plugin::OpCode,
        index: i32,
        value: isize,
        ptr: *mut c_void,
        opt: f32,
    ) -> isize {
        dispatch_effect(self.get_effect(), opcode, index, value, ptr, opt)
    }
}

unsafe impl Send for PluginParametersInstance {}
unsafe impl Sync for PluginParametersInstance {}

impl Drop for PluginInstance {
    fn drop(&mut self) {
        if self.processing {
            self.dispatch(plugin::OpCode::StopProcess, 0, 0, ptr::null_mut(), 0.0);
            self.processing = false;
        }
        if self.resumed {
            self.dispatch(plugin::OpCode::StateChanged, 0, 0, ptr::null_mut(), 0.0);
            self.resumed = false;
        }
        // Prevent any new or concurrent PluginParameters / EditorInstance FFI
        // calls and wait for all in-flight calls to complete before closing the
        // editor or tearing down `AEffect`.
        self.params.begin_shutdown();
        if self.editor_open.swap(false, Ordering::AcqRel) {
            self.params
                .dispatch_unchecked(plugin::OpCode::EditorClose, 0, 0, ptr::null_mut(), 0.0);
        }
        // effClose may destroy AEffect. Capture our host owner first, retain it
        // for callbacks during shutdown, and never touch the effect afterwards.
        let host = unsafe {
            AtomicIsize::from_ptr(ptr::addr_of_mut!((*self.params.get_effect()).reserved1)).load(Ordering::Acquire)
        };
        self.params
            .dispatch_unchecked(plugin::OpCode::Shutdown, 0, 0, ptr::null_mut(), 0.0);
        unsafe {
            if host != 0 {
                (self.host_dropper)(host);
            }
        }
    }
}

/// The editor of an externally loaded VST plugin.
struct EditorInstance {
    params: Arc<PluginParametersInstance>,
    _lib: Arc<Library>,
    claimed: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
}

impl Drop for EditorInstance {
    fn drop(&mut self) {
        self.close();
        self.claimed.store(false, Ordering::Release);
    }
}

impl EditorInstance {
    fn get_rect(&self) -> Option<Rect> {
        let _guard = self.params.enter_call()?;
        let mut rect: *mut Rect = std::ptr::null_mut();
        let rect_ptr: *mut *mut Rect = &mut rect;

        let result = self
            .params
            .dispatch_unchecked(plugin::OpCode::EditorGetRect, 0, 0, rect_ptr as *mut c_void, 0.0);

        if result == 0 || rect.is_null() {
            return None;
        }
        Some(unsafe { *rect }) // TODO: Who owns rect? Who should free the memory?
    }
}

impl Editor for EditorInstance {
    fn size(&self) -> (i32, i32) {
        // Assuming coordinate origins from top-left
        match self.get_rect() {
            None => (0, 0),
            Some(rect) => (
                i32::from(rect.right) - i32::from(rect.left),
                i32::from(rect.bottom) - i32::from(rect.top),
            ),
        }
    }

    fn position(&self) -> (i32, i32) {
        // Assuming coordinate origins from top-left
        match self.get_rect() {
            None => (0, 0),
            Some(rect) => (i32::from(rect.left), i32::from(rect.top)),
        }
    }

    fn idle(&mut self) {
        let Some(_guard) = self.params.enter_call() else {
            return;
        };
        if self.open.load(Ordering::Acquire) {
            self.params
                .dispatch_unchecked(plugin::OpCode::EditorIdle, 0, 0, ptr::null_mut(), 0.0);
        }
    }

    fn close(&mut self) {
        let Some(_guard) = self.params.enter_call() else {
            return;
        };
        if self.open.swap(false, Ordering::AcqRel) {
            self.params
                .dispatch_unchecked(plugin::OpCode::EditorClose, 0, 0, ptr::null_mut(), 0.0);
        }
    }

    fn open(&mut self, parent: *mut c_void) -> bool {
        let Some(_guard) = self.params.enter_call() else {
            return false;
        };
        let result = self
            .params
            .dispatch_unchecked(plugin::OpCode::EditorOpen, 0, 0, parent, 0.0);

        let opened = result == 1;
        if opened {
            self.open.store(true, Ordering::Release);
        }

        opened
    }

    fn is_open(&mut self) -> bool {
        !self.params.closing.load(Ordering::Acquire) && self.open.load(Ordering::Acquire)
    }
}

impl<T: Host + 'static> PluginLoader<T> {
    /// Load a plugin at the given path with the given host.
    ///
    /// Because plugins may be invoked from multiple threads, the host must be passed in via an
    /// `Arc<T>` object (`Host: Send + Sync`).
    ///
    /// Upon success, this method returns a [`PluginLoader`](.) object which you can use to call
    /// [`instance`](#method.instance) to create a new instance of the plugin.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::path::Path;
    /// # use std::sync::Arc;
    /// # use vst::host::{Host, PluginLoader};
    /// # let path = Path::new(".");
    /// # struct MyHost;
    /// # impl MyHost { fn new() -> MyHost { MyHost } }
    /// # impl Host for MyHost {
    /// #     fn automate(&self, _: i32, _: f32) {}
    /// #     fn get_plugin_id(&self) -> i32 { 0 }
    /// # }
    /// // ...
    /// let host = Arc::new(MyHost::new());
    ///
    /// let mut plugin = PluginLoader::load(path, host.clone()).unwrap();
    ///
    /// let instance = plugin.instance().unwrap();
    /// // ...
    /// ```
    ///
    /// # Linux/Windows
    ///   * This should be a path to the library, typically ending in `.so`/`.dll`.
    ///   * Possible full path: `/home/overdrivenpotato/.vst/u-he/Zebra2.64.so`
    ///   * Possible full path: `C:\Program Files (x86)\VSTPlugins\iZotope Ozone 5.dll`
    ///
    /// # OS X
    ///   * This should point to the mach-o file within the `.vst` bundle.
    ///   * Plugin: `/Library/Audio/Plug-Ins/VST/iZotope Ozone 5.vst`
    ///   * Possible full path:
    ///     `/Library/Audio/Plug-Ins/VST/iZotope Ozone 5.vst/Contents/MacOS/PluginHooksVST`
    pub fn load(path: &Path, host: Arc<T>) -> Result<PluginLoader<T>, PluginLoadError> {
        // Try loading the library at the given path
        unsafe {
            let lib = match Library::new(path) {
                Ok(l) => l,
                Err(_) => return Err(PluginLoadError::InvalidPath),
            };

            Ok(PluginLoader {
                main:
                    // Search the library for the VSTAPI entry point
                    match lib
                        .get::<PluginMain>(b"VSTPluginMain")
                        // Several otherwise valid legacy Windows VST2 plug-ins
                        // export the pre-2.4 entry-point name only. Hosts in the
                        // field still support it, so keep this compatibility
                        // fallback isolated to the loader.
                        .or_else(|_| lib.get::<PluginMain>(b"main"))
                    {
                        Ok(symbol) => *symbol,
                        Err(_) => return Err(PluginLoadError::NotAPlugin),
                    }
                ,
                lib: Arc::new(lib),
                host,
            })
        }
    }

    /// Try to create an instance of this VST plugin.
    ///
    /// If the instance is successfully created, a [`PluginInstance`](struct.PluginInstance.html)
    /// is returned. This struct implements the [`Plugin` trait](../plugin/trait.Plugin.html).
    pub fn instance(&mut self) -> Result<PluginInstance, PluginLoadError> {
        // Hold `LOAD_MUTEX` and keep `LOAD_HOST` populated across `VSTPluginMain`
        // until `(*effect).reserved1` is atomically published (or validation fails).
        let load_host_guard = LoadHostGuard::install(Arc::clone(&self.host));
        let effect = unsafe { (self.main)(callback_wrapper::<T>) };

        if effect.is_null() {
            return Err(PluginLoadError::InstanceFailed);
        }

        unsafe {
            let dispatcher_null = std::ptr::addr_of!((*effect).dispatcher)
                .cast::<usize>()
                .read_unaligned()
                == 0;
            let set_parameter_null = std::ptr::addr_of!((*effect).setParameter)
                .cast::<usize>()
                .read_unaligned()
                == 0;
            let get_parameter_null = std::ptr::addr_of!((*effect).getParameter)
                .cast::<usize>()
                .read_unaligned()
                == 0;
            let process_replacing_null = std::ptr::addr_of!((*effect).processReplacing)
                .cast::<usize>()
                .read_unaligned()
                == 0;
            if dispatcher_null || set_parameter_null || get_parameter_null || process_replacing_null {
                return Err(PluginLoadError::NotAPlugin);
            }

            let raw = &*effect;
            let flags = PluginFlags::from_bits_truncate(raw.flags);
            if raw.magic != VST_MAGIC
                || !flags.contains(PluginFlags::CAN_REPLACING)
                || raw.numPrograms < 0
                || raw.numParams < 0
                || raw.numInputs < 0
                || raw.numOutputs < 0
            {
                return Err(PluginLoadError::NotAPlugin);
            }
        }

        unsafe {
            // Move the host to the heap and publish it atomically to `AEffect::reserved1`
            // so concurrent plugin threads observing it see the initialized allocation.
            let host_ptr = Box::into_raw(Box::new(Arc::clone(&self.host))) as isize;
            AtomicIsize::from_ptr(ptr::addr_of_mut!((*effect).reserved1)).store(host_ptr, Ordering::Release);
        }

        drop(load_host_guard);

        let instance = PluginInstance::new(effect, Arc::clone(&self.lib), drop_host::<T>);

        let api_ver = instance.dispatch(plugin::OpCode::GetApiVersion, 0, 0, ptr::null_mut(), 0.0);
        if api_ver >= 2400 {
            Ok(instance)
        } else {
            trace!("Could not load plugin with api version {}", api_ver);
            Err(PluginLoadError::InvalidApiVersion)
        }
    }
}

impl PluginInstance {
    fn new(effect: *mut AEffect, lib: Arc<Library>, host_dropper: unsafe fn(isize)) -> PluginInstance {
        use plugin::OpCode as op;

        let params = Arc::new(PluginParametersInstance::new(effect));
        let mut plug = PluginInstance {
            params,
            lib,
            info: Default::default(),
            editor_claimed: Arc::new(AtomicBool::new(false)),
            editor_open: Arc::new(AtomicBool::new(false)),
            has_editor: false,
            processing: false,
            resumed: false,
            host_dropper,
        };

        unsafe {
            let effect: &AEffect = &*effect;
            let flags = PluginFlags::from_bits_truncate(effect.flags);
            plug.has_editor = flags.contains(PluginFlags::HAS_EDITOR);

            plug.info = Info {
                name: plug.read_string(op::GetProductName, VST2_HOST_STRING_BUFFER_LEN),
                vendor: plug.read_string(op::GetVendorName, VST2_HOST_STRING_BUFFER_LEN),

                presets: effect.numPrograms,
                parameters: effect.numParams,
                inputs: effect.numInputs,
                outputs: effect.numOutputs,

                midi_inputs: 0,
                midi_outputs: 0,

                unique_id: effect.uniqueId,
                version: effect.version,

                category: Category::try_from(plug.opcode(op::GetCategory)).unwrap_or(Category::Unknown),

                initial_delay: effect.initialDelay,

                preset_chunks: flags.intersects(PluginFlags::PROGRAM_CHUNKS),
                f64_precision: flags.intersects(PluginFlags::CAN_DOUBLE_REPLACING),
                silent_when_stopped: flags.intersects(PluginFlags::NO_SOUND_IN_STOP),
            };
        }

        plug
    }

    /// Enumerate one class from a VST2 Shell plug-in. Repeated calls return
    /// successive `(unique_id, name)` pairs until the shell returns zero.
    pub fn shell_next_plugin(&self) -> Option<(i32, String)> {
        let mut name = [0i8; VST2_HOST_STRING_BUFFER_LEN];
        let id = self.dispatch(plugin::OpCode::ShellGetNextPlugin, 0, 0, name.as_mut_ptr().cast(), 0.0) as i32;
        if id == 0 {
            return None;
        }
        let bytes = name
            .iter()
            .take_while(|value| **value != 0)
            .map(|value| *value as u8)
            .collect::<Vec<_>>();
        Some((id, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Dispatch a variable-length `VstEvents*` buffer without fabricating an
    /// undersized `&api::Events` reference.
    pub fn process_events_raw(&mut self, events: *const api::Events) {
        if events.is_null() {
            return;
        }
        self.dispatch(plugin::OpCode::ProcessEvents, 0, 0, events as *mut _, 0.0);
    }
}

fn dispatch_effect(
    effect: *mut AEffect,
    opcode: plugin::OpCode,
    index: i32,
    value: isize,
    ptr: *mut c_void,
    opt: f32,
) -> isize {
    if effect.is_null() {
        panic!("Plugin was not loaded correctly.");
    }
    let dispatcher_ptr = unsafe {
        std::ptr::addr_of!((*effect).dispatcher)
            .cast::<usize>()
            .read_unaligned()
    };
    if dispatcher_ptr == 0 {
        panic!("Plugin was not loaded correctly.");
    }
    let dispatcher = unsafe { (*effect).dispatcher };
    dispatcher(effect, opcode.into(), index, value, ptr, opt)
}

trait Dispatch {
    fn get_effect(&self) -> *mut AEffect;

    /// Send a dispatch message to the plugin.
    fn dispatch(&self, opcode: plugin::OpCode, index: i32, value: isize, ptr: *mut c_void, opt: f32) -> isize {
        dispatch_effect(self.get_effect(), opcode, index, value, ptr, opt)
    }

    /// Send a lone opcode with no parameters.
    fn opcode(&self, opcode: plugin::OpCode) -> isize {
        self.dispatch(opcode, 0, 0, ptr::null_mut(), 0.0)
    }

    /// Like `dispatch`, except takes a `&str` to send via `ptr`.
    fn write_string(&self, opcode: plugin::OpCode, index: i32, value: isize, string: &str, opt: f32) -> isize {
        let string = CString::new(string).expect("Invalid string data");
        self.dispatch(opcode, index, value, string.as_ptr() as *mut c_void, opt)
    }

    fn read_string(&self, opcode: plugin::OpCode, max: usize) -> String {
        self.read_string_param(opcode, 0, 0, 0.0, max)
    }

    fn read_string_param(&self, opcode: plugin::OpCode, index: i32, value: isize, opt: f32, max: usize) -> String {
        let mut buf = vec![0; max];
        self.dispatch(opcode, index, value, buf.as_mut_ptr() as *mut c_void, opt);
        String::from_utf8_lossy(&buf)
            .chars()
            .take_while(|c| *c != '\0')
            .collect()
    }
}

impl Dispatch for PluginInstance {
    fn get_effect(&self) -> *mut AEffect {
        self.params.get_effect()
    }
}

impl Dispatch for PluginParametersInstance {
    fn get_effect(&self) -> *mut AEffect {
        unsafe { *self.effect.get() }
    }

    fn dispatch(&self, opcode: plugin::OpCode, index: i32, value: isize, ptr: *mut c_void, opt: f32) -> isize {
        let Some(_guard) = self.enter_call() else {
            return 0;
        };
        self.dispatch_unchecked(opcode, index, value, ptr, opt)
    }
}

impl Plugin for PluginInstance {
    fn get_info(&self) -> plugin::Info {
        self.info.clone()
    }

    fn new(_host: HostCallback) -> Self {
        // Plugin::new is only called on client side and PluginInstance is only used on host side
        unreachable!()
    }

    fn init(&mut self) {
        self.opcode(plugin::OpCode::Initialize);
    }

    fn set_sample_rate(&mut self, rate: f32) {
        self.dispatch(plugin::OpCode::SetSampleRate, 0, 0, ptr::null_mut(), rate);
    }

    fn set_block_size(&mut self, size: i64) {
        self.dispatch(plugin::OpCode::SetBlockSize, 0, size as isize, ptr::null_mut(), 0.0);
    }

    fn resume(&mut self) {
        self.dispatch(plugin::OpCode::StateChanged, 0, 1, ptr::null_mut(), 0.0);
        self.resumed = true;
    }

    fn suspend(&mut self) {
        if self.processing {
            self.stop_process();
        }
        self.dispatch(plugin::OpCode::StateChanged, 0, 0, ptr::null_mut(), 0.0);
        self.resumed = false;
    }

    fn start_process(&mut self) {
        self.dispatch(plugin::OpCode::StartProcess, 0, 0, ptr::null_mut(), 0.0);
        self.processing = true;
    }

    fn stop_process(&mut self) {
        self.dispatch(plugin::OpCode::StopProcess, 0, 0, ptr::null_mut(), 0.0);
        self.processing = false;
    }

    fn vendor_specific(&mut self, index: i32, value: isize, ptr: *mut c_void, opt: f32) -> isize {
        self.dispatch(plugin::OpCode::VendorSpecific, index, value, ptr, opt)
    }

    fn can_do(&self, can_do: plugin::CanDo) -> Supported {
        let s: String = can_do.into();
        Supported::from(self.write_string(plugin::OpCode::CanDo, 0, 0, &s, 0.0)).unwrap_or(Supported::Maybe)
    }

    fn get_tail_size(&self) -> isize {
        self.opcode(plugin::OpCode::GetTailSize)
    }

    fn process(&mut self, buffer: &mut AudioBuffer<f32>) {
        if buffer.input_count() < self.info.inputs as usize {
            panic!("Too few inputs in AudioBuffer");
        }
        if buffer.output_count() < self.info.outputs as usize {
            panic!("Too few outputs in AudioBuffer");
        }
        let inputs = if buffer.raw_inputs().is_empty() {
            ptr::null()
        } else {
            buffer.raw_inputs().as_ptr() as *const *const _
        };
        let outputs = if buffer.raw_outputs().is_empty() {
            ptr::null_mut()
        } else {
            buffer.raw_outputs().as_mut_ptr() as *mut *mut _
        };
        unsafe { ((*self.get_effect()).processReplacing)(self.get_effect(), inputs, outputs, buffer.samples() as i32) }
    }

    fn process_f64(&mut self, buffer: &mut AudioBuffer<f64>) {
        if buffer.input_count() < self.info.inputs as usize {
            panic!("Too few inputs in AudioBuffer");
        }
        if buffer.output_count() < self.info.outputs as usize {
            panic!("Too few outputs in AudioBuffer");
        }
        let effect = self.get_effect();
        let proc_ptr = unsafe {
            std::ptr::addr_of!((*effect).processReplacingF64)
                .cast::<usize>()
                .read_unaligned()
        };
        if proc_ptr == 0 {
            let (_, mut outputs) = buffer.split();
            for out in outputs.into_iter() {
                out.fill(0.0);
            }
            return;
        }
        let inputs = if buffer.raw_inputs().is_empty() {
            ptr::null()
        } else {
            buffer.raw_inputs().as_ptr() as *const *const _
        };
        let outputs = if buffer.raw_outputs().is_empty() {
            ptr::null_mut()
        } else {
            buffer.raw_outputs().as_mut_ptr() as *mut *mut _
        };
        unsafe { ((*effect).processReplacingF64)(effect, inputs, outputs, buffer.samples() as i32) }
    }

    fn process_events(&mut self, events: &api::Events) {
        self.dispatch(plugin::OpCode::ProcessEvents, 0, 0, events as *const _ as *mut _, 0.0);
    }

    fn get_input_info(&self, input: i32) -> ChannelInfo {
        let mut props: api::ChannelProperties = unsafe { std::mem::zeroed() };
        let ptr = &mut props as *mut _ as *mut c_void;
        self.dispatch(plugin::OpCode::GetInputInfo, input, 0, ptr, 0.0);
        ChannelInfo::from(props)
    }

    fn get_output_info(&self, output: i32) -> ChannelInfo {
        let mut props: api::ChannelProperties = unsafe { std::mem::zeroed() };
        let ptr = &mut props as *mut _ as *mut c_void;
        self.dispatch(plugin::OpCode::GetOutputInfo, output, 0, ptr, 0.0);
        ChannelInfo::from(props)
    }

    fn get_parameter_object(&mut self) -> Arc<dyn PluginParameters> {
        Arc::clone(&self.params) as Arc<dyn PluginParameters>
    }

    fn get_editor(&mut self) -> Option<Box<dyn Editor>> {
        if !self.has_editor || self.editor_claimed.swap(true, Ordering::AcqRel) {
            // An editor is already active, the caller should be using the active editor instead of
            // requesting for a new one.
            return None;
        }

        Some(Box::new(EditorInstance {
            params: self.params.clone(),
            _lib: Arc::clone(&self.lib),
            claimed: Arc::clone(&self.editor_claimed),
            open: Arc::clone(&self.editor_open),
        }))
    }
}

impl PluginParameters for PluginParametersInstance {
    fn change_preset(&self, preset: i32) {
        self.dispatch(plugin::OpCode::ChangePreset, 0, preset as isize, ptr::null_mut(), 0.0);
    }

    fn get_preset_num(&self) -> i32 {
        self.opcode(plugin::OpCode::GetCurrentPresetNum) as i32
    }

    fn set_preset_name(&self, name: String) {
        self.write_string(plugin::OpCode::SetCurrentPresetName, 0, 0, &name, 0.0);
    }

    fn get_preset_name(&self, preset: i32) -> String {
        self.read_string_param(
            plugin::OpCode::GetPresetName,
            preset,
            0,
            0.0,
            VST2_HOST_STRING_BUFFER_LEN,
        )
    }

    fn get_parameter_label(&self, index: i32) -> String {
        self.read_string_param(
            plugin::OpCode::GetParameterLabel,
            index,
            0,
            0.0,
            VST2_HOST_STRING_BUFFER_LEN,
        )
    }

    fn get_parameter_text(&self, index: i32) -> String {
        self.read_string_param(
            plugin::OpCode::GetParameterDisplay,
            index,
            0,
            0.0,
            VST2_HOST_STRING_BUFFER_LEN,
        )
    }

    fn get_parameter_name(&self, index: i32) -> String {
        self.read_string_param(
            plugin::OpCode::GetParameterName,
            index,
            0,
            0.0,
            VST2_HOST_STRING_BUFFER_LEN,
        )
    }

    fn get_parameter(&self, index: i32) -> f32 {
        let Some(_guard) = self.enter_call() else {
            return 0.0;
        };
        unsafe { ((*self.get_effect()).getParameter)(self.get_effect(), index) }
    }

    fn set_parameter(&self, index: i32, value: f32) {
        let Some(_guard) = self.enter_call() else {
            return;
        };
        unsafe { ((*self.get_effect()).setParameter)(self.get_effect(), index, value) }
    }

    fn can_be_automated(&self, index: i32) -> bool {
        self.dispatch(plugin::OpCode::CanBeAutomated, index, 0, ptr::null_mut(), 0.0) > 0
    }

    fn string_to_parameter(&self, index: i32, text: String) -> bool {
        self.write_string(plugin::OpCode::StringToParameter, index, 0, &text, 0.0) > 0
    }

    // TODO: Editor

    fn get_preset_data(&self) -> Vec<u8> {
        let Some(_guard) = self.enter_call() else {
            return Vec::new();
        };
        // Create a pointer that can be updated from the plugin.
        let mut ptr: *mut u8 = ptr::null_mut();
        let len = self.dispatch_unchecked(
            plugin::OpCode::GetData,
            1, /*preset*/
            0,
            &mut ptr as *mut *mut u8 as *mut c_void,
            0.0,
        );
        if len <= 0 || len as usize > MAX_HOST_CHUNK_BYTES || ptr.is_null() {
            Vec::new()
        } else {
            let slice = unsafe { slice::from_raw_parts(ptr, len as usize) };
            slice.to_vec()
        }
    }

    fn get_bank_data(&self) -> Vec<u8> {
        let Some(_guard) = self.enter_call() else {
            return Vec::new();
        };
        // Create a pointer that can be updated from the plugin.
        let mut ptr: *mut u8 = ptr::null_mut();
        let len = self.dispatch_unchecked(
            plugin::OpCode::GetData,
            0, /*bank*/
            0,
            &mut ptr as *mut *mut u8 as *mut c_void,
            0.0,
        );
        if len <= 0 || len as usize > MAX_HOST_CHUNK_BYTES || ptr.is_null() {
            Vec::new()
        } else {
            let slice = unsafe { slice::from_raw_parts(ptr, len as usize) };
            slice.to_vec()
        }
    }

    fn load_preset_data(&self, data: &[u8]) -> bool {
        if data.len() > MAX_HOST_CHUNK_BYTES {
            return false;
        }
        self.dispatch(
            plugin::OpCode::SetData,
            1,
            data.len() as isize,
            data.as_ptr() as *mut c_void,
            0.0,
        ) != 0
    }

    fn load_bank_data(&self, data: &[u8]) -> bool {
        if data.len() > MAX_HOST_CHUNK_BYTES {
            return false;
        }
        self.dispatch(
            plugin::OpCode::SetData,
            0,
            data.len() as isize,
            data.as_ptr() as *mut c_void,
            0.0,
        ) != 0
    }
}

/// Used for constructing `AudioBuffer` instances on the host.
///
/// This struct contains all necessary allocations for an `AudioBuffer` apart
/// from the actual sample arrays. This way, the inner processing loop can
/// be allocation free even if `AudioBuffer` instances are repeatedly created.
///
/// ```rust
/// # use vst::host::HostBuffer;
/// # use vst::plugin::Plugin;
/// # fn test<P: Plugin>(plugin: &mut P) {
/// let mut host_buffer: HostBuffer<f32> = HostBuffer::new(2, 2);
/// let inputs = vec![vec![0.0; 1000]; 2];
/// let mut outputs = vec![vec![0.0; 1000]; 2];
/// let mut audio_buffer = host_buffer.bind(&inputs, &mut outputs);
/// plugin.process(&mut audio_buffer);
/// # }
/// ```
pub struct HostBuffer<T: Float> {
    inputs: Vec<*const T>,
    outputs: Vec<*mut T>,
}

impl<T: Float> HostBuffer<T> {
    /// Create a `HostBuffer` for a given number of input and output channels.
    pub fn new(input_count: usize, output_count: usize) -> HostBuffer<T> {
        HostBuffer {
            inputs: vec![ptr::null(); input_count],
            outputs: vec![ptr::null_mut(); output_count],
        }
    }

    /// Create a `HostBuffer` for the number of input and output channels
    /// specified in an `Info` struct.
    pub fn from_info(info: &Info) -> HostBuffer<T> {
        HostBuffer::new(info.inputs as usize, info.outputs as usize)
    }

    /// Bind sample arrays to the `HostBuffer` to create an `AudioBuffer` to pass to a plugin.
    ///
    /// # Panics
    /// This function will panic if more inputs or outputs are supplied than the `HostBuffer`
    /// was created for, or if the sample arrays do not all have the same length.
    pub fn bind<'a, I, O>(&'a mut self, input_arrays: &[I], output_arrays: &mut [O]) -> AudioBuffer<'a, T>
    where
        I: AsRef<[T]> + 'a,
        O: AsMut<[T]> + 'a,
    {
        // Check that number of desired inputs and outputs fit in allocation
        if input_arrays.len() > self.inputs.len() {
            panic!("Too many inputs for HostBuffer");
        }
        if output_arrays.len() > self.outputs.len() {
            panic!("Too many outputs for HostBuffer");
        }

        // Initialize raw pointers and find common length
        let mut length = None;
        for (i, input) in input_arrays.iter().map(|r| r.as_ref()).enumerate() {
            self.inputs[i] = input.as_ptr();
            match length {
                None => length = Some(input.len()),
                Some(old_length) => {
                    if input.len() != old_length {
                        panic!("Mismatching lengths of input arrays");
                    }
                }
            }
        }
        for (i, output) in output_arrays.iter_mut().map(|r| r.as_mut()).enumerate() {
            self.outputs[i] = output.as_mut_ptr();
            match length {
                None => length = Some(output.len()),
                Some(old_length) => {
                    if output.len() != old_length {
                        panic!("Mismatching lengths of output arrays");
                    }
                }
            }
        }
        let length = length.unwrap_or(0);

        // Construct AudioBuffer
        unsafe {
            AudioBuffer::from_raw(
                input_arrays.len(),
                output_arrays.len(),
                self.inputs.as_ptr(),
                self.outputs.as_mut_ptr(),
                length,
            )
        }
    }

    /// Number of input channels supported by this `HostBuffer`.
    pub fn input_count(&self) -> usize {
        self.inputs.len()
    }

    /// Number of output channels supported by this `HostBuffer`.
    pub fn output_count(&self) -> usize {
        self.outputs.len()
    }
}

/// Temporary type-tagged host slot used while `VSTPluginMain` executes before
/// `AEffect::reserved1` is atomically published.
///
/// `LOAD_MUTEX` serializes concurrent `PluginLoader::instance()` calls, and
/// `LOAD_HOST` stores `(TypeId::of::<T>(), Arc<dyn Host + 'static>)` so
/// `callback_wrapper::<T>` can clone the `Arc` under a brief read lock, verify
/// the host type, and release the read lock before dispatching into host code.
type LoadHostSlot = Option<(TypeId, Arc<dyn Host + 'static>)>;
static LOAD_HOST: RwLock<LoadHostSlot> = RwLock::new(None);
static LOAD_MUTEX: Mutex<()> = Mutex::new(());

struct LoadHostGuard<'a> {
    _load_guard: std::sync::MutexGuard<'a, ()>,
}

impl<'a> LoadHostGuard<'a> {
    fn install<T: Host + 'static>(host: Arc<T>) -> Self {
        let load_guard = LOAD_MUTEX.lock().unwrap_or_else(|error| error.into_inner());
        let mut slot = LOAD_HOST.write().unwrap_or_else(|error| error.into_inner());
        *slot = Some((TypeId::of::<T>(), host as Arc<dyn Host + 'static>));
        // Release the write lock before calling plugin code so callbacks taking
        // `LOAD_HOST.read()` never self-deadlock.
        drop(slot);
        Self {
            _load_guard: load_guard,
        }
    }
}

impl Drop for LoadHostGuard<'_> {
    fn drop(&mut self) {
        let mut slot = LOAD_HOST.write().unwrap_or_else(|error| error.into_inner());
        *slot = None;
    }
}

unsafe fn drop_host<T: Host>(raw: isize) {
    drop(Box::from_raw(raw as *mut Arc<T>));
}

/// Function passed to plugin to handle dispatching host opcodes.
extern "C" fn callback_wrapper<T: Host + 'static>(
    effect: *mut AEffect,
    opcode: i32,
    index: i32,
    value: isize,
    ptr: *mut c_void,
    opt: f32,
) -> isize {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        // If the effect pointer is not null and the host pointer has been
        // published, use the per-instance host directly.
        let reserved = if effect.is_null() {
            0
        } else {
            AtomicIsize::from_ptr(ptr::addr_of_mut!((*effect).reserved1)).load(Ordering::Acquire)
        };
        if reserved != 0 {
            let host_box = reserved as *const Arc<T>;
            let host = &**host_box;

            interfaces::host_dispatch(host, effect, opcode, index, value, ptr, opt)
        } else {
            // Fallback during plugin initialization (or null-effect callback).
            // Clone the Arc and drop the read guard before calling host code.
            let host = {
                let slot = LOAD_HOST.read().unwrap_or_else(|error| error.into_inner());
                match slot.as_ref() {
                    Some((type_id, host)) if *type_id == TypeId::of::<T>() => Arc::clone(host),
                    _ => return 0,
                }
            };

            interfaces::host_dispatch(host.as_ref(), effect, opcode, index, value, ptr, opt)
        }
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use crate::host::HostBuffer;

    #[cfg(windows)]
    #[test]
    fn shutdown_releases_host_even_when_plugin_invalidates_aeffect_storage() {
        use super::*;

        struct TestHost;
        impl Host for TestHost {
            fn get_sample_rate(&self) -> isize {
                48_000
            }
        }
        struct TestPlugin;
        impl Plugin for TestPlugin {
            fn new(_: HostCallback) -> Self {
                Self
            }
            fn get_info(&self) -> Info {
                Info::default()
            }
        }
        extern "C" fn version_callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        extern "C" fn dispatcher(
            effect: *mut AEffect,
            opcode: i32,
            index: i32,
            value: isize,
            ptr: *mut c_void,
            opt: f32,
        ) -> isize {
            if opcode == i32::from(plugin::OpCode::Shutdown) {
                // Keep the allocation readable for a deterministic regression:
                // real effClose implementations may free it entirely.
                unsafe {
                    (*effect).reserved2 =
                        callback_wrapper::<TestHost>(effect, OpCode::GetSampleRate.into(), 0, 0, ptr::null_mut(), 0.0);
                    (*effect).reserved1 = 0;
                }
                0
            } else {
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            }
        }

        let host = Arc::new(TestHost);
        let effect = crate::main::<TestPlugin>(version_callback);
        unsafe {
            (*effect).dispatcher = dispatcher;
            (*effect).reserved1 = Box::into_raw(Box::new(host.clone())) as isize;
        }
        let library = libloading::os::windows::Library::this().unwrap();
        let instance = PluginInstance::new(effect, Arc::new(library.into()), drop_host::<TestHost>);
        drop(instance);
        let close_callback_id = unsafe { (*effect).reserved2 };
        interfaces::dispatch(effect, plugin::OpCode::Shutdown.into(), 0, 0, ptr::null_mut(), 0.0);
        assert_eq!(close_callback_id, 48_000, "host must stay available during effClose");
        assert_eq!(
            Arc::strong_count(&host),
            1,
            "effClose must release the captured host without rereading AEffect"
        );
    }

    #[test]
    fn shell_current_id_callback_returns_selected_class() {
        use super::*;
        struct ShellHost;
        impl Host for ShellHost {
            fn get_plugin_id(&self) -> i32 {
                0x8765_4321u32 as i32
            }
        }
        let host = ShellHost;
        assert_eq!(
            interfaces::host_dispatch(
                &host,
                ptr::null_mut(),
                OpCode::CurrentId.into(),
                0,
                0,
                ptr::null_mut(),
                0.0
            ),
            0x8765_4321u32 as i32 as isize
        );
    }

    #[test]
    fn native_chunk_restore_reports_plugin_acceptance() {
        use super::*;

        #[derive(Default)]
        struct ChunkParameters(AtomicUsize);
        impl PluginParameters for ChunkParameters {
            fn get_parameter(&self, _: i32) -> f32 {
                self.0.load(Ordering::Relaxed) as f32
            }
            fn load_bank_data(&self, data: &[u8]) -> bool {
                if data != b"bank" {
                    return false;
                }
                self.0.store(1, Ordering::Relaxed);
                true
            }
            fn load_preset_data(&self, data: &[u8]) -> bool {
                if data != b"preset" {
                    return false;
                }
                self.0.store(2, Ordering::Relaxed);
                true
            }
        }
        struct ChunkPlugin(Arc<ChunkParameters>);
        impl Plugin for ChunkPlugin {
            fn new(_: HostCallback) -> Self {
                Self(Arc::default())
            }
            fn get_info(&self) -> Info {
                Info {
                    parameters: 1,
                    preset_chunks: true,
                    ..Info::default()
                }
            }
            fn get_parameter_object(&mut self) -> Arc<dyn PluginParameters> {
                self.0.clone()
            }
        }
        extern "C" fn callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        let effect = crate::main::<ChunkPlugin>(callback);
        let parameters = PluginParametersInstance::new(effect);
        let bank_accepted = parameters.load_bank_data(b"bank");
        let bank_value = parameters.get_parameter(0);
        let preset_accepted = parameters.load_preset_data(b"preset");
        let preset_value = parameters.get_parameter(0);
        let invalid_accepted = parameters.load_preset_data(b"invalid");
        interfaces::dispatch(effect, plugin::OpCode::Shutdown.into(), 0, 0, ptr::null_mut(), 0.0);
        assert_eq!(bank_value, 1.0);
        assert_eq!(preset_value, 2.0);
        assert!(
            bank_accepted,
            "a successfully loaded native bank must not trigger parameter fallback"
        );
        assert!(
            preset_accepted,
            "a successfully loaded native preset must not trigger parameter fallback"
        );
        assert!(!invalid_accepted);
    }

    #[test]
    fn host_buffer() {
        const LENGTH: usize = 1_000_000;
        let mut host_buffer: HostBuffer<f32> = HostBuffer::new(2, 2);
        let input_left = vec![1.0; LENGTH];
        let input_right = vec![1.0; LENGTH];
        let mut output_left = vec![0.0; LENGTH];
        let mut output_right = vec![0.0; LENGTH];
        {
            let mut audio_buffer = {
                // Slices given to `bind` need not persist, but the sample arrays do.
                let inputs = [&input_left, &input_right];
                let mut outputs = [&mut output_left, &mut output_right];
                host_buffer.bind(&inputs, &mut outputs)
            };
            for (input, output) in audio_buffer.zip() {
                for (i, o) in input.iter().zip(output) {
                    *o = *i * 2.0;
                }
            }
        }
        assert_eq!(output_left, vec![2.0; LENGTH]);
        assert_eq!(output_right, vec![2.0; LENGTH]);
    }

    #[test]
    fn rect_has_c_layout() {
        use crate::editor::Rect;
        use std::mem::{align_of, size_of};
        use std::ptr::addr_of;

        assert_eq!(size_of::<Rect>(), 8);
        assert_eq!(align_of::<Rect>(), 2);
        let rect = Rect {
            top: 1,
            left: 2,
            bottom: 3,
            right: 4,
        };
        let base = addr_of!(rect) as usize;
        assert_eq!(addr_of!(rect.top) as usize - base, 0);
        assert_eq!(addr_of!(rect.left) as usize - base, 2);
        assert_eq!(addr_of!(rect.bottom) as usize - base, 4);
        assert_eq!(addr_of!(rect.right) as usize - base, 6);
    }

    #[test]
    fn callback_wrapper_ignores_mismatched_host_type_in_load_slot() {
        use super::*;

        struct HostA;
        impl Host for HostA {
            fn get_sample_rate(&self) -> isize {
                44_100
            }
        }
        struct HostB;
        impl Host for HostB {
            fn get_sample_rate(&self) -> isize {
                96_000
            }
        }

        let guard = LoadHostGuard::install(Arc::new(HostA));
        assert_eq!(
            callback_wrapper::<HostB>(
                ptr::null_mut(),
                OpCode::GetSampleRate.into(),
                0,
                0,
                ptr::null_mut(),
                0.0
            ),
            0,
            "mismatched host type must not dereference another loader's host"
        );
        assert_eq!(
            callback_wrapper::<HostA>(
                ptr::null_mut(),
                OpCode::GetSampleRate.into(),
                0,
                0,
                ptr::null_mut(),
                0.0
            ),
            44_100,
            "matching host type must resolve through LOAD_HOST during initialization"
        );
        drop(guard);
        assert_eq!(
            callback_wrapper::<HostA>(
                ptr::null_mut(),
                OpCode::GetSampleRate.into(),
                0,
                0,
                ptr::null_mut(),
                0.0
            ),
            0,
            "dropping LoadHostGuard must clear LOAD_HOST cleanly"
        );
    }

    #[cfg(windows)]
    #[test]
    fn editor_size_widens_i16_before_subtraction() {
        use super::*;

        struct RectPlugin;
        impl Plugin for RectPlugin {
            fn new(_: HostCallback) -> Self {
                Self
            }
            fn get_info(&self) -> Info {
                Info::default()
            }
        }
        extern "C" fn version_callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        static WIDE_RECT: Rect = Rect {
            top: -200,
            left: -100,
            bottom: 32_600,
            right: 32_700,
        };
        extern "C" fn dispatcher(
            effect: *mut AEffect,
            opcode: i32,
            index: i32,
            value: isize,
            ptr: *mut c_void,
            opt: f32,
        ) -> isize {
            if opcode == i32::from(plugin::OpCode::EditorGetRect) {
                unsafe {
                    *(ptr as *mut *const Rect) = ptr::addr_of!(WIDE_RECT);
                }
                1
            } else {
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            }
        }

        struct NoopHost;
        impl Host for NoopHost {}

        let effect = crate::main::<RectPlugin>(version_callback);
        unsafe {
            (*effect).flags |= PluginFlags::HAS_EDITOR.bits();
            (*effect).dispatcher = dispatcher;
        }
        let library = libloading::os::windows::Library::this().unwrap();
        let mut instance = PluginInstance::new(effect, Arc::new(library.into()), drop_host::<NoopHost>);
        let editor = instance.get_editor().expect("plugin exposes an editor");
        assert_eq!(editor.size(), (32_800, 32_800));
        assert_eq!(editor.position(), (-100, -200));
        drop(editor);
        drop(instance);
    }

    #[cfg(windows)]
    #[test]
    fn dropping_plugin_with_unopened_editor_skips_eff_edit_close() {
        use super::*;

        static CLOSE_COUNT: AtomicUsize = AtomicUsize::new(0);
        static SHUTDOWN_COUNT: AtomicUsize = AtomicUsize::new(0);
        CLOSE_COUNT.store(0, Ordering::SeqCst);
        SHUTDOWN_COUNT.store(0, Ordering::SeqCst);

        struct UnopenedEditorPlugin;
        impl Plugin for UnopenedEditorPlugin {
            fn new(_: HostCallback) -> Self {
                Self
            }
            fn get_info(&self) -> Info {
                Info::default()
            }
        }
        extern "C" fn version_callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        extern "C" fn dispatcher(
            effect: *mut AEffect,
            opcode: i32,
            index: i32,
            value: isize,
            ptr: *mut c_void,
            opt: f32,
        ) -> isize {
            if opcode == i32::from(plugin::OpCode::EditorClose) {
                CLOSE_COUNT.fetch_add(1, Ordering::SeqCst);
                0
            } else if opcode == i32::from(plugin::OpCode::Shutdown) {
                SHUTDOWN_COUNT.fetch_add(1, Ordering::SeqCst);
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            } else {
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            }
        }
        struct NoopHost;
        impl Host for NoopHost {}

        let effect = crate::main::<UnopenedEditorPlugin>(version_callback);
        unsafe {
            (*effect).flags |= PluginFlags::HAS_EDITOR.bits();
            (*effect).dispatcher = dispatcher;
        }
        let library = libloading::os::windows::Library::this().unwrap();
        let mut instance = PluginInstance::new(effect, Arc::new(library.into()), drop_host::<NoopHost>);
        let editor = instance.get_editor().expect("editor claimed");
        assert!(
            instance.get_editor().is_none(),
            "second claim must be rejected while held"
        );
        drop(instance);
        assert_eq!(SHUTDOWN_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(
            CLOSE_COUNT.load(Ordering::SeqCst),
            0,
            "unopened editor must never trigger effEditClose on plugin drop"
        );
        drop(editor);
        assert_eq!(CLOSE_COUNT.load(Ordering::SeqCst), 0);
    }

    #[cfg(windows)]
    #[test]
    fn editor_close_dispatched_at_most_once_and_post_drop_calls_are_inert() {
        use super::*;

        static CLOSE_COUNT: AtomicUsize = AtomicUsize::new(0);
        static SHUTDOWN_COUNT: AtomicUsize = AtomicUsize::new(0);
        static POST_SHUTDOWN_CALLS: AtomicUsize = AtomicUsize::new(0);
        static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);
        CLOSE_COUNT.store(0, Ordering::SeqCst);
        SHUTDOWN_COUNT.store(0, Ordering::SeqCst);
        POST_SHUTDOWN_CALLS.store(0, Ordering::SeqCst);
        SHUTDOWN_DONE.store(false, Ordering::SeqCst);

        struct GatedPlugin;
        impl Plugin for GatedPlugin {
            fn new(_: HostCallback) -> Self {
                Self
            }
            fn get_info(&self) -> Info {
                Info {
                    parameters: 1,
                    ..Info::default()
                }
            }
        }
        extern "C" fn version_callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        extern "C" fn get_param(_: *mut AEffect, _: i32) -> f32 {
            if SHUTDOWN_DONE.load(Ordering::SeqCst) {
                POST_SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
            }
            0.75
        }
        extern "C" fn set_param(_: *mut AEffect, _: i32, _: f32) {
            if SHUTDOWN_DONE.load(Ordering::SeqCst) {
                POST_SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
            }
        }
        extern "C" fn dispatcher(
            effect: *mut AEffect,
            opcode: i32,
            index: i32,
            value: isize,
            ptr: *mut c_void,
            opt: f32,
        ) -> isize {
            if SHUTDOWN_DONE.load(Ordering::SeqCst) {
                POST_SHUTDOWN_CALLS.fetch_add(1, Ordering::SeqCst);
                return 0;
            }
            if opcode == i32::from(plugin::OpCode::EditorOpen) {
                1
            } else if opcode == i32::from(plugin::OpCode::EditorClose) {
                assert_eq!(
                    SHUTDOWN_COUNT.load(Ordering::SeqCst),
                    0,
                    "effEditClose must run before effClose"
                );
                CLOSE_COUNT.fetch_add(1, Ordering::SeqCst);
                0
            } else if opcode == i32::from(plugin::OpCode::Shutdown) {
                SHUTDOWN_COUNT.fetch_add(1, Ordering::SeqCst);
                SHUTDOWN_DONE.store(true, Ordering::SeqCst);
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            } else {
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            }
        }
        struct NoopHost;
        impl Host for NoopHost {}

        let effect = crate::main::<GatedPlugin>(version_callback);
        unsafe {
            (*effect).flags |= PluginFlags::HAS_EDITOR.bits();
            (*effect).dispatcher = dispatcher;
            (*effect).getParameter = get_param;
            (*effect).setParameter = set_param;
        }
        let library = libloading::os::windows::Library::this().unwrap();
        let mut instance = PluginInstance::new(effect, Arc::new(library.into()), drop_host::<NoopHost>);
        let params = instance.get_parameter_object();
        let mut editor = instance.get_editor().expect("editor claimed");
        assert!(editor.open(ptr::null_mut()));
        assert!(editor.is_open());
        assert_eq!(params.get_parameter(0), 0.75);

        drop(instance);
        assert_eq!(CLOSE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(SHUTDOWN_COUNT.load(Ordering::SeqCst), 1);

        // Surviving PluginParameters and EditorInstance handles must become inert
        // without dereferencing the destroyed AEffect.
        assert_eq!(params.get_parameter(0), 0.0);
        params.set_parameter(0, 0.25);
        assert_eq!(params.get_preset_num(), 0);
        assert!(params.get_bank_data().is_empty());
        assert!(params.get_preset_data().is_empty());
        assert!(!editor.is_open());
        assert_eq!(editor.size(), (0, 0));
        editor.idle();
        assert!(!editor.open(ptr::null_mut()));
        editor.close();
        drop(editor);
        drop(params);

        assert_eq!(CLOSE_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(POST_SHUTDOWN_CALLS.load(Ordering::SeqCst), 0);
    }

    #[cfg(windows)]
    #[test]
    fn process_and_process_f64_pass_null_pointers_for_zero_channel_buffers() {
        use super::*;

        static F32_INPUTS_NULL: AtomicBool = AtomicBool::new(false);
        static F32_OUTPUTS_NON_NULL: AtomicBool = AtomicBool::new(false);
        static F64_INPUTS_NULL: AtomicBool = AtomicBool::new(false);
        static F64_OUTPUTS_NON_NULL: AtomicBool = AtomicBool::new(false);
        F32_INPUTS_NULL.store(false, Ordering::SeqCst);
        F32_OUTPUTS_NON_NULL.store(false, Ordering::SeqCst);
        F64_INPUTS_NULL.store(false, Ordering::SeqCst);
        F64_OUTPUTS_NON_NULL.store(false, Ordering::SeqCst);

        struct ZeroInputSynth;
        impl Plugin for ZeroInputSynth {
            fn new(_: HostCallback) -> Self {
                Self
            }
            fn get_info(&self) -> Info {
                Info {
                    inputs: 0,
                    outputs: 2,
                    f64_precision: true,
                    ..Info::default()
                }
            }
        }
        extern "C" fn version_callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        extern "C" fn process_f32(_: *mut AEffect, inputs: *const *const f32, outputs: *mut *mut f32, _: i32) {
            F32_INPUTS_NULL.store(inputs.is_null(), Ordering::SeqCst);
            F32_OUTPUTS_NON_NULL.store(!outputs.is_null(), Ordering::SeqCst);
        }
        extern "C" fn process_f64_cb(_: *mut AEffect, inputs: *const *const f64, outputs: *mut *mut f64, _: i32) {
            F64_INPUTS_NULL.store(inputs.is_null(), Ordering::SeqCst);
            F64_OUTPUTS_NON_NULL.store(!outputs.is_null(), Ordering::SeqCst);
        }
        struct NoopHost;
        impl Host for NoopHost {}

        let effect = crate::main::<ZeroInputSynth>(version_callback);
        unsafe {
            (*effect).processReplacing = process_f32;
            (*effect).processReplacingF64 = process_f64_cb;
        }
        let library = libloading::os::windows::Library::this().unwrap();
        let mut instance = PluginInstance::new(effect, Arc::new(library.into()), drop_host::<NoopHost>);

        let mut host_buf_f32: HostBuffer<f32> = HostBuffer::new(0, 2);
        let inputs_f32: [&[f32]; 0] = [];
        let mut out_l_f32 = [0.0f32; 8];
        let mut out_r_f32 = [0.0f32; 8];
        let mut outputs_f32 = [&mut out_l_f32[..], &mut out_r_f32[..]];
        let mut buf_f32 = host_buf_f32.bind(&inputs_f32, &mut outputs_f32);
        instance.process(&mut buf_f32);

        let mut host_buf_f64: HostBuffer<f64> = HostBuffer::new(0, 2);
        let inputs_f64: [&[f64]; 0] = [];
        let mut out_l_f64 = [0.0f64; 8];
        let mut out_r_f64 = [0.0f64; 8];
        let mut outputs_f64 = [&mut out_l_f64[..], &mut out_r_f64[..]];
        let mut buf_f64 = host_buf_f64.bind(&inputs_f64, &mut outputs_f64);
        instance.process_f64(&mut buf_f64);

        assert!(F32_INPUTS_NULL.load(Ordering::SeqCst));
        assert!(F32_OUTPUTS_NON_NULL.load(Ordering::SeqCst));
        assert!(F64_INPUTS_NULL.load(Ordering::SeqCst));
        assert!(F64_OUTPUTS_NON_NULL.load(Ordering::SeqCst));
    }

    #[cfg(windows)]
    #[test]
    fn editor_idle_dispatches_only_while_open() {
        use super::*;

        static IDLE_COUNT: AtomicUsize = AtomicUsize::new(0);
        static CLOSE_COUNT: AtomicUsize = AtomicUsize::new(0);
        IDLE_COUNT.store(0, Ordering::SeqCst);
        CLOSE_COUNT.store(0, Ordering::SeqCst);

        struct IdlePlugin;
        impl Plugin for IdlePlugin {
            fn new(_: HostCallback) -> Self {
                Self
            }
            fn get_info(&self) -> Info {
                Info::default()
            }
        }
        extern "C" fn version_callback(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
            2400
        }
        extern "C" fn dispatcher(
            effect: *mut AEffect,
            opcode: i32,
            index: i32,
            value: isize,
            ptr: *mut c_void,
            opt: f32,
        ) -> isize {
            if opcode == i32::from(plugin::OpCode::EditorOpen) {
                1
            } else if opcode == i32::from(plugin::OpCode::EditorIdle) {
                IDLE_COUNT.fetch_add(1, Ordering::SeqCst);
                0
            } else if opcode == i32::from(plugin::OpCode::EditorClose) {
                CLOSE_COUNT.fetch_add(1, Ordering::SeqCst);
                0
            } else {
                interfaces::dispatch(effect, opcode, index, value, ptr, opt)
            }
        }
        struct NoopHost;
        impl Host for NoopHost {}

        let effect = crate::main::<IdlePlugin>(version_callback);
        unsafe {
            (*effect).flags |= PluginFlags::HAS_EDITOR.bits();
            (*effect).dispatcher = dispatcher;
        }
        let library = libloading::os::windows::Library::this().unwrap();
        let mut instance = PluginInstance::new(effect, Arc::new(library.into()), drop_host::<NoopHost>);
        let mut editor = instance.get_editor().expect("editor claimed");

        editor.idle();
        assert_eq!(IDLE_COUNT.load(Ordering::SeqCst), 0, "idle before open must be a no-op");

        assert!(editor.open(ptr::null_mut()));
        editor.idle();
        editor.idle();
        assert_eq!(
            IDLE_COUNT.load(Ordering::SeqCst),
            2,
            "idle while open must dispatch EditorIdle"
        );

        editor.close();
        assert_eq!(CLOSE_COUNT.load(Ordering::SeqCst), 1);
        editor.idle();
        assert_eq!(IDLE_COUNT.load(Ordering::SeqCst), 2, "idle after close must be a no-op");

        drop(editor);
        drop(instance);
        assert_eq!(CLOSE_COUNT.load(Ordering::SeqCst), 1);
    }
}
