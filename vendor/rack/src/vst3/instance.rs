use crate::{
    Error, MidiEvent, MidiEventKind, ParameterInfo, PluginInfo, PluginInstance, PresetInfo, Result,
};
use std::ffi::CString;
use std::marker::PhantomData;
use std::os::raw::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use super::ffi;
use super::util::map_error;

struct Vst3PluginOwner {
    inner: NonNull<ffi::RackVST3Plugin>,
}

// Safety: Vst3PluginOwner owns the underlying C++ RackVST3Plugin allocation
// exclusively and frees it once when the final Arc owner drops. Concurrent
// GUI/plugin operations are serialized on the C++ RackVST3ControlBlock mutex.
unsafe impl Send for Vst3PluginOwner {}
unsafe impl Sync for Vst3PluginOwner {}

impl Vst3PluginOwner {
    fn as_ptr(&self) -> *mut ffi::RackVST3Plugin {
        self.inner.as_ptr()
    }
}

impl Drop for Vst3PluginOwner {
    fn drop(&mut self) {
        unsafe {
            ffi::rack_vst3_plugin_free(self.inner.as_ptr());
        }
    }
}

/// An instantiated VST3 plugin
///
/// # Thread Safety
///
/// This type is `Send` but not `Sync`:
/// - `Send`: The plugin can be moved between threads safely
/// - NOT `Sync`: Multiple threads should not access the plugin simultaneously
///   without synchronization. Wrap in `Arc<Mutex<>>` if shared access is needed.
pub struct Vst3Plugin {
    owner: Arc<Vst3PluginOwner>,
    info: PluginInfo,
    // Pre-allocated pointer arrays for zero-allocation process() calls
    input_ptrs: Vec<*const f32>,
    output_ptrs: Vec<*mut f32>,
    // Channel configuration (queried from VST3 during initialize)
    input_channels: usize,
    output_channels: usize,
    // Reused by send_midi(); the realtime path never grows this allocation.
    midi_events: Vec<ffi::RackVST3MidiEvent>,
    // PhantomData<*const ()> makes this type !Sync while keeping it Send
    _not_sync: PhantomData<*const ()>,
}

pub struct Vst3PluginGui {
    inner: NonNull<ffi::RackVST3Gui>,
    // Declared after `inner` so `Vst3PluginGui::drop` frees the C++ GUI handle
    // before decrementing the plugin owner refcount.
    _owner: Arc<Vst3PluginOwner>,
    _not_sync: PhantomData<*const ()>,
}

// Safety: Vst3Plugin can be sent between threads because:
// 1. Each plugin instance owns its C++ state exclusively
// 2. The plugin doesn't share mutable state with other instances
// 3. VST3 plugins are designed to be movable between threads (host requirement)
unsafe impl Send for Vst3Plugin {}
unsafe impl Send for Vst3PluginGui {}

// Note: Vst3Plugin is NOT Sync due to PhantomData<*const ()>
// This is intentional - VST3 instances require synchronization for shared access

impl Vst3Plugin {
    /// Remaining space in the preallocated MIDI batch, including any events
    /// already queued by earlier calls to `send_midi` before `process`.
    pub fn remaining_midi_capacity(&self) -> usize {
        if self.midi_reset_pending() {
            return 0;
        }
        self.midi_events
            .capacity()
            .saturating_sub(self.midi_events.len())
    }

    /// Admit an emergency panic even when the ordinary MIDI batch is full.
    /// Call only from the same serialized thread as process().
    pub fn request_midi_reset(&mut self) -> Result<()> {
        let result = unsafe { ffi::rack_vst3_plugin_request_midi_reset(self.owner.as_ptr()) };
        if result != ffi::RACK_VST3_OK {
            return Err(map_error(result));
        }
        self.midi_events.clear();
        Ok(())
    }

    pub fn midi_reset_pending(&self) -> bool {
        unsafe { ffi::rack_vst3_plugin_midi_reset_pending(self.owner.as_ptr()) != 0 }
    }

    /// Create a new VST3 plugin instance
    pub(crate) fn new(info: &PluginInfo) -> Result<Self> {
        unsafe {
            // Convert path to CString
            let path_str = info
                .path
                .to_str()
                .ok_or_else(|| Error::Other("Plugin path contains invalid UTF-8".to_string()))?;
            let path = CString::new(path_str)
                .map_err(|_| Error::Other("Plugin path contains null byte".to_string()))?;

            // Convert unique_id to CString
            let unique_id = CString::new(info.unique_id.as_str())
                .map_err(|_| Error::Other("Invalid unique_id (contains null byte)".to_string()))?;

            // Create plugin instance via FFI
            let ptr = ffi::rack_vst3_plugin_new(path.as_ptr(), unique_id.as_ptr());
            if ptr.is_null() {
                return Err(Error::PluginNotFound(format!(
                    "Failed to create VST3 instance for {}",
                    info.name
                )));
            }

            Ok(Self {
                owner: Arc::new(Vst3PluginOwner {
                    inner: NonNull::new(ptr).expect("pointer is non-null after null check"),
                }),
                info: info.clone(),
                input_ptrs: Vec::new(),
                output_ptrs: Vec::new(),
                input_channels: 0,
                output_channels: 0,
                midi_events: Vec::with_capacity(512),
                _not_sync: PhantomData,
            })
        }
    }

    pub fn editor_size(&self) -> Result<(f32, f32)> {
        unsafe {
            let mut width = 0.0f32;
            let mut height = 0.0f32;
            let result =
                ffi::rack_vst3_plugin_editor_size(self.owner.as_ptr(), &mut width, &mut height);
            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }
            Ok((width, height))
        }
    }

    pub fn create_gui(&mut self) -> Result<Vst3PluginGui> {
        unsafe {
            let ptr = ffi::rack_vst3_plugin_create_gui(self.owner.as_ptr());
            let inner = NonNull::new(ptr).ok_or_else(|| {
                Error::Other(format!(
                    "Plugin '{}' does not expose a VST3 editor",
                    self.info.name
                ))
            })?;
            Ok(Vst3PluginGui {
                inner,
                _owner: Arc::clone(&self.owner),
                _not_sync: PhantomData,
            })
        }
    }

    pub fn input_channels(&self) -> usize {
        self.input_channels
    }

    pub fn output_channels(&self) -> usize {
        self.output_channels
    }

    pub fn latency_samples(&self) -> u32 {
        unsafe { ffi::rack_vst3_plugin_get_latency_samples(self.owner.as_ptr()) }
    }

    /// Enqueue a normalized value directly into the current audio block. This
    /// is only valid from the thread that immediately calls process().
    pub fn set_parameter_audio(&mut self, index: usize, value: f32) -> Result<()> {
        let index = u32::try_from(index).map_err(|_| Error::InvalidParameter(index))?;
        let result = unsafe {
            ffi::rack_vst3_plugin_set_parameter_audio(
                self.owner.as_ptr(),
                index,
                value.clamp(0.0, 1.0),
            )
        };
        if result == ffi::RACK_VST3_OK {
            Ok(())
        } else {
            Err(map_error(result))
        }
    }

    /// Prepare sidecar restoration while the audio stream is stopped. Older
    /// queued UI values must not overwrite the forthcoming audio commands.
    pub fn prepare_live_parameter_restore(&mut self, indices: &[usize]) -> Result<()> {
        let indices = indices
            .iter()
            .map(|&index| u32::try_from(index).map_err(|_| Error::InvalidParameter(index)))
            .collect::<Result<Vec<_>>>()?;
        let count = u32::try_from(indices.len())
            .map_err(|_| Error::Other("Too many restored parameters".into()))?;
        let result = unsafe {
            ffi::rack_vst3_plugin_prepare_live_parameter_restore(
                self.owner.as_ptr(),
                indices.as_ptr(),
                count,
            )
        };
        if result == ffi::RACK_VST3_OK {
            Ok(())
        } else {
            Err(map_error(result))
        }
    }

    /// Returns the sparse set of persistent parameters explicitly modified by
    /// the host, the native editor, a program change, or the processor.
    pub fn tracked_parameters(&mut self) -> Result<Vec<(u32, f32)>> {
        let count = unsafe { ffi::rack_vst3_plugin_tracked_parameter_count(self.owner.as_ptr()) };
        if count < 0 {
            return Err(map_error(count));
        }
        let mut tracked = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            let mut id = 0u32;
            let mut value = 0.0f32;
            let idx = u32::try_from(index).map_err(|_| Error::InvalidParameter(index))?;
            let result = unsafe {
                ffi::rack_vst3_plugin_get_tracked_parameter(
                    self.owner.as_ptr(),
                    idx,
                    &mut id,
                    &mut value,
                )
            };
            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }
            if value.is_finite() {
                tracked.push((id, value.clamp(0.0, 1.0)));
            }
        }
        Ok(tracked)
    }
}

impl Vst3PluginGui {
    pub fn attach(&mut self, parent: *mut c_void) -> Result<()> {
        unsafe {
            let result = ffi::rack_vst3_gui_attach(self.inner.as_ptr(), parent);
            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }
            Ok(())
        }
    }

    pub fn detach(&mut self) -> Result<()> {
        unsafe {
            let result = ffi::rack_vst3_gui_detach(self.inner.as_ptr());
            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }
            Ok(())
        }
    }

    pub fn size(&self) -> Result<(f32, f32)> {
        unsafe {
            let mut width = 0.0f32;
            let mut height = 0.0f32;
            let result = ffi::rack_vst3_gui_get_size(self.inner.as_ptr(), &mut width, &mut height);
            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }
            Ok((width, height))
        }
    }

    /// Notify the native view after the host window moves to a monitor with a
    /// different DPI. A plug-in that does not implement content scaling treats
    /// this as a successful no-op.
    pub fn set_content_scale_factor(&mut self, factor: f32) -> Result<()> {
        if !factor.is_finite() || factor <= 0.0 {
            return Err(Error::Other(
                "Invalid VST3 content scale factor".to_string(),
            ));
        }
        let result =
            unsafe { ffi::rack_vst3_gui_set_content_scale_factor(self.inner.as_ptr(), factor) };
        if result == ffi::RACK_VST3_OK {
            Ok(())
        } else {
            Err(map_error(result))
        }
    }
}

impl Drop for Vst3PluginGui {
    fn drop(&mut self) {
        unsafe {
            ffi::rack_vst3_gui_free(self.inner.as_ptr());
        }
    }
}

impl PluginInstance for Vst3Plugin {
    fn initialize(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        let max_block = u32::try_from(max_block_size)
            .map_err(|_| Error::Other("Block size exceeds u32 range".to_string()))?;
        unsafe {
            let result =
                ffi::rack_vst3_plugin_initialize(self.owner.as_ptr(), sample_rate, max_block);

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            // Query actual channel configuration
            let input_channels = ffi::rack_vst3_plugin_get_input_channels(self.owner.as_ptr());
            let output_channels = ffi::rack_vst3_plugin_get_output_channels(self.owner.as_ptr());

            if input_channels < 0 || output_channels < 0 {
                return Err(Error::Other(
                    "Failed to query channel configuration".to_string(),
                ));
            }

            self.input_channels = input_channels as usize;
            self.output_channels = output_channels as usize;

            // Pre-allocate pointer arrays for zero-allocation process() calls
            // Reserve capacity to avoid reallocation even if channel counts are unusual
            self.input_ptrs = Vec::with_capacity(self.input_channels.max(8));
            self.output_ptrs = Vec::with_capacity(self.output_channels.max(8));

            // Initialize with null pointers (will be filled in process())
            self.input_ptrs
                .resize(self.input_channels, std::ptr::null());
            self.output_ptrs
                .resize(self.output_channels, std::ptr::null_mut());

            Ok(())
        }
    }

    fn reset(&mut self) -> Result<()> {
        unsafe {
            let result = ffi::rack_vst3_plugin_reset(self.owner.as_ptr());

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            Ok(())
        }
    }

    fn process(
        &mut self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        num_frames: usize,
    ) -> Result<()> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        // Validate channel counts match plugin configuration
        if inputs.len() != self.input_channels {
            return Err(Error::Other(format!(
                "Input channel count mismatch: plugin expects {}, got {}",
                self.input_channels,
                inputs.len()
            )));
        }
        if outputs.len() != self.output_channels {
            return Err(Error::Other(format!(
                "Output channel count mismatch: plugin expects {}, got {}",
                self.output_channels,
                outputs.len()
            )));
        }

        // Defense-in-depth: output buses must exist, but instrument plugins can
        // validly expose zero audio inputs and rely solely on MIDI.
        if outputs.is_empty() {
            return Err(Error::Other("Empty output channels".to_string()));
        }

        // Validate all channels have the same length
        for (i, input) in inputs.iter().enumerate() {
            if input.len() < num_frames {
                return Err(Error::Other(format!(
                    "Input channel {} has {} samples, need at least {}",
                    i,
                    input.len(),
                    num_frames
                )));
            }
        }

        for (i, output) in outputs.iter().enumerate() {
            if output.len() < num_frames {
                return Err(Error::Other(format!(
                    "Output channel {} has {} samples, need at least {}",
                    i,
                    output.len(),
                    num_frames
                )));
            }
        }

        // Reuse pre-allocated pointer arrays (zero-allocation hot path)
        // Fill with current buffer pointers
        for (i, input_ch) in inputs.iter().enumerate() {
            self.input_ptrs[i] = input_ch.as_ptr();
        }
        for (i, output_ch) in outputs.iter_mut().enumerate() {
            self.output_ptrs[i] = output_ch.as_mut_ptr();
        }

        let midi_len = u32::try_from(self.midi_events.len())
            .map_err(|_| Error::Other("MIDI event count exceeds u32 range".to_string()))?;
        let in_len = u32::try_from(inputs.len())
            .map_err(|_| Error::Other("Input channel count exceeds u32 range".to_string()))?;
        let out_len = u32::try_from(outputs.len())
            .map_err(|_| Error::Other("Output channel count exceeds u32 range".to_string()))?;
        let frames_u32 = u32::try_from(num_frames)
            .map_err(|_| Error::Other("Frame count exceeds u32 range".to_string()))?;

        unsafe {
            let result = ffi::rack_vst3_plugin_process_with_midi(
                self.owner.as_ptr(),
                self.midi_events.as_ptr(),
                midi_len,
                self.input_ptrs.as_ptr(),
                in_len,
                self.output_ptrs.as_ptr(),
                out_len,
                frames_u32,
            );
            self.midi_events.clear();

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            Ok(())
        }
    }

    fn parameter_count(&self) -> usize {
        unsafe {
            let count = ffi::rack_vst3_plugin_parameter_count(self.owner.as_ptr());
            if count < 0 {
                0
            } else {
                count as usize
            }
        }
    }

    fn parameter_info(&self, index: usize) -> Result<ParameterInfo> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        unsafe {
            let mut name = vec![0i8; 256];
            let mut unit = vec![0i8; 32];
            let mut min = 0.0f32;
            let mut max = 0.0f32;
            let mut default_value = 0.0f32;
            let mut parameter_id = 0u32;
            let mut flags = 0u32;
            let mut step_count = 0i32;
            let mut unit_id = 0i32;

            let idx = u32::try_from(index).map_err(|_| Error::InvalidParameter(index))?;
            let result = ffi::rack_vst3_plugin_parameter_info(
                self.owner.as_ptr(),
                idx,
                name.as_mut_ptr(),
                name.len(),
                &mut min,
                &mut max,
                &mut default_value,
                &mut parameter_id,
                &mut flags,
                &mut step_count,
                &mut unit_id,
                unit.as_mut_ptr(),
                unit.len(),
            );

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            // Guarantee NUL termination before CStr conversion even on buggy plug-ins
            if let Some(last) = name.last_mut() {
                *last = 0;
            }
            let name_cstr = std::ffi::CStr::from_ptr(name.as_ptr());
            let name_str = name_cstr
                .to_str()
                .map_err(|e| Error::Other(format!("Invalid UTF-8 in parameter name: {}", e)))?
                .to_string();

            if let Some(last) = unit.last_mut() {
                *last = 0;
            }
            let unit_cstr = std::ffi::CStr::from_ptr(unit.as_ptr());
            let unit_str = unit_cstr
                .to_str()
                .map_err(|e| Error::Other(format!("Invalid UTF-8 in parameter unit: {}", e)))?
                .to_string();

            Ok(ParameterInfo {
                index,
                id: parameter_id,
                flags,
                step_count,
                unit_id,
                name: name_str,
                min,
                max,
                default: default_value,
                unit: unit_str,
            })
        }
    }

    fn get_parameter(&self, index: usize) -> Result<f32> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }
        let index = u32::try_from(index).map_err(|_| Error::InvalidParameter(index))?;

        unsafe {
            let mut value = 0.0f32;
            let result =
                ffi::rack_vst3_plugin_get_parameter(self.owner.as_ptr(), index, &mut value);

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            Ok(value)
        }
    }

    fn set_parameter(&mut self, index: usize, value: f32) -> Result<()> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }
        let index = u32::try_from(index).map_err(|_| Error::InvalidParameter(index))?;

        unsafe {
            let result = ffi::rack_vst3_plugin_set_parameter(self.owner.as_ptr(), index, value);

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            Ok(())
        }
    }

    fn send_midi(&mut self, events: &[MidiEvent]) -> Result<()> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        if events.is_empty() {
            return Ok(());
        }

        if self.midi_events.len().saturating_add(events.len()) > self.midi_events.capacity() {
            return Err(Error::Other(format!(
                "VST3 MIDI batch exceeds preallocated capacity: {} > {}",
                self.midi_events.len().saturating_add(events.len()),
                self.midi_events.capacity()
            )));
        }
        for event in events {
            let (status, data1, data2, channel) = match &event.kind {
                MidiEventKind::NoteOn {
                    note,
                    velocity,
                    channel,
                } => (0x90, *note, *velocity, *channel),
                MidiEventKind::NoteOff {
                    note,
                    velocity,
                    channel,
                } => (0x80, *note, *velocity, *channel),
                MidiEventKind::PolyphonicAftertouch {
                    note,
                    pressure,
                    channel,
                } => (0xA0, *note, *pressure, *channel),
                MidiEventKind::ControlChange {
                    controller,
                    value,
                    channel,
                } => (0xB0, *controller, *value, *channel),
                MidiEventKind::ProgramChange { program, channel } => (0xC0, *program, 0, *channel),
                MidiEventKind::ChannelAftertouch { pressure, channel } => {
                    (0xD0, *pressure, 0, *channel)
                }
                MidiEventKind::PitchBend { value, channel } => {
                    // Pitch bend is 14-bit (0-16383), centered at 8192
                    let lsb = (value & 0x7F) as u8;
                    let msb = ((value >> 7) & 0x7F) as u8;
                    (0xE0, lsb, msb, *channel)
                }
                // System messages don't have a channel - skip them for now
                // VST3 doesn't have a standard way to send system real-time messages
                MidiEventKind::TimingClock
                | MidiEventKind::Start
                | MidiEventKind::Continue
                | MidiEventKind::Stop
                | MidiEventKind::ActiveSensing
                | MidiEventKind::SystemReset => {
                    continue; // Skip system messages
                }
            };

            self.midi_events.push(ffi::RackVST3MidiEvent {
                sample_offset: event.sample_offset,
                status,
                data1,
                data2,
                channel,
            });
        }

        Ok(())
    }

    fn preset_count(&self) -> Result<usize> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        unsafe {
            let count = ffi::rack_vst3_plugin_get_preset_count(self.owner.as_ptr());
            if count < 0 {
                Ok(0) // Plugin has no presets
            } else {
                Ok(count as usize)
            }
        }
    }

    fn preset_info(&self, index: usize) -> Result<PresetInfo> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        unsafe {
            let mut name = vec![0i8; 256];
            let mut preset_number: i32 = 0;

            let idx = u32::try_from(index).map_err(|_| Error::InvalidParameter(index))?;
            let result = ffi::rack_vst3_plugin_get_preset_info(
                self.owner.as_ptr(),
                idx,
                name.as_mut_ptr(),
                name.len(),
                &mut preset_number,
            );

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            if let Some(last) = name.last_mut() {
                *last = 0;
            }
            // Convert name to String
            let name_cstr = std::ffi::CStr::from_ptr(name.as_ptr());
            let name_str = name_cstr
                .to_str()
                .map_err(|e| Error::Other(format!("Invalid UTF-8 in preset name: {}", e)))?
                .to_string();

            Ok(PresetInfo {
                index,
                name: name_str,
                preset_number,
            })
        }
    }

    fn load_preset(&mut self, preset_number: i32) -> Result<()> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        unsafe {
            let result = ffi::rack_vst3_plugin_load_preset(self.owner.as_ptr(), preset_number);

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            Ok(())
        }
    }

    fn get_state(&self) -> Result<Vec<u8>> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        const MAX_VST3_STATE_BYTES: usize = 256 * 1024 * 1024;

        struct StateCopyContext {
            data: Vec<u8>,
            error: Option<Error>,
        }

        unsafe extern "C" fn copy_state_callback(
            context: *mut c_void,
            data: *const u8,
            size: usize,
        ) -> std::os::raw::c_int {
            let ctx = &mut *(context as *mut StateCopyContext);
            if size == 0 {
                ctx.error = Some(Error::Other("Failed to get plugin state size".to_string()));
                return ffi::RACK_VST3_ERROR_GENERIC;
            }
            if size > MAX_VST3_STATE_BYTES {
                ctx.error = Some(Error::Other(format!(
                    "Plugin state size ({size} bytes) exceeds {} MiB limit",
                    MAX_VST3_STATE_BYTES / (1024 * 1024)
                )));
                return ffi::RACK_VST3_ERROR_INVALID_PARAM;
            }
            if data.is_null() {
                ctx.error = Some(Error::Other(
                    "VST3 state callback received null data pointer".to_string(),
                ));
                return ffi::RACK_VST3_ERROR_INVALID_PARAM;
            }
            if let Err(err) = ctx.data.try_reserve_exact(size) {
                ctx.error = Some(Error::Other(format!(
                    "Failed to allocate VST3 state buffer ({size} bytes): {err}"
                )));
                return ffi::RACK_VST3_ERROR_GENERIC;
            }
            let slice = std::slice::from_raw_parts(data, size);
            ctx.data.extend_from_slice(slice);
            ffi::RACK_VST3_OK
        }

        let mut ctx = StateCopyContext {
            data: Vec::new(),
            error: None,
        };

        let result = unsafe {
            ffi::rack_vst3_plugin_copy_state(
                self.owner.as_ptr(),
                copy_state_callback,
                (&mut ctx as *mut StateCopyContext).cast::<c_void>(),
            )
        };

        if let Some(err) = ctx.error {
            return Err(err);
        }
        if result != ffi::RACK_VST3_OK {
            return Err(map_error(result));
        }
        Ok(ctx.data)
    }

    fn set_state(&mut self, data: &[u8]) -> Result<()> {
        if !self.is_initialized() {
            return Err(Error::NotInitialized);
        }

        if data.is_empty() {
            return Err(Error::Other("State data is empty".to_string()));
        }

        unsafe {
            let result =
                ffi::rack_vst3_plugin_set_state(self.owner.as_ptr(), data.as_ptr(), data.len());

            if result != ffi::RACK_VST3_OK {
                return Err(map_error(result));
            }

            Ok(())
        }
    }

    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn is_initialized(&self) -> bool {
        unsafe {
            let result = ffi::rack_vst3_plugin_is_initialized(self.owner.as_ptr());
            result > 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PluginScanner;

    fn get_test_plugin() -> Result<(crate::vst3::Vst3Scanner, PluginInfo)> {
        let scanner = crate::vst3::Vst3Scanner::new()?;
        let path = std::env::var_os("RACK_TEST_VST3_PATH").ok_or_else(|| {
            Error::Other("Set RACK_TEST_VST3_PATH to an explicit native test fixture".into())
        })?;
        let plugins = scanner.scan_path(std::path::Path::new(&path))?;

        if plugins.is_empty() {
            return Err(Error::Other(
                "No VST3 plugins found for testing".to_string(),
            ));
        }

        Ok((scanner, plugins[0].clone()))
    }

    #[test]
    #[ignore = "Requires an explicit RACK_TEST_VST3_PATH fixture; run native compatibility tests separately"]
    fn test_plugin_creation() {
        let (scanner, info) = get_test_plugin()
            .expect("An explicit, loadable RACK_TEST_VST3_PATH fixture is required");

        let result = scanner.load(&info);
        assert!(result.is_ok(), "Plugin creation should succeed");
    }

    #[test]
    #[ignore = "Requires an explicit RACK_TEST_VST3_PATH fixture; run native compatibility tests separately"]
    fn test_plugin_initialize() {
        let (scanner, info) = get_test_plugin()
            .expect("An explicit, loadable RACK_TEST_VST3_PATH fixture is required");

        let mut plugin = scanner.load(&info).expect("Plugin creation should succeed");
        let result = plugin.initialize(48000.0, 512);
        assert!(result.is_ok(), "Plugin initialization should succeed");
        assert!(plugin.is_initialized(), "Plugin should be initialized");
    }

    #[test]
    #[ignore = "Requires an explicit RACK_TEST_VST3_PATH fixture; run native compatibility tests separately"]
    fn test_drop_behavior() {
        let (scanner, info) = get_test_plugin()
            .expect("An explicit, loadable RACK_TEST_VST3_PATH fixture is required");

        {
            let _plugin = scanner.load(&info).expect("Plugin creation should succeed");
        } // Plugin dropped here
          // If Drop is implemented correctly, this shouldn't leak or crash
    }

    #[test]
    #[ignore = "Requires an explicit RACK_TEST_VST3_PATH fixture; run native compatibility tests separately"]
    fn test_parameter_range_clamping() {
        let (scanner, info) = get_test_plugin()
            .expect("An explicit, loadable RACK_TEST_VST3_PATH fixture is required");

        let mut plugin = scanner.load(&info).expect("Plugin creation should succeed");
        plugin
            .initialize(48000.0, 512)
            .expect("Plugin initialization should succeed");

        let count = plugin.parameter_count();
        if count == 0 {
            println!("Plugin has no parameters, skipping clamping test");
            return;
        }

        // Test setting values outside 0.0-1.0 range (should be clamped by C++ layer)
        plugin
            .set_parameter(0, 2.0)
            .expect("Should handle value > 1.0");
        let value = plugin.get_parameter(0).expect("Failed to get parameter");
        assert!(
            value <= 1.0,
            "Value > 1.0 should be clamped to 1.0, got {}",
            value
        );

        plugin
            .set_parameter(0, -1.0)
            .expect("Should handle value < 0.0");
        let value = plugin.get_parameter(0).expect("Failed to get parameter");
        assert!(
            value >= 0.0,
            "Value < 0.0 should be clamped to 0.0, got {}",
            value
        );
    }

    #[test]
    #[ignore = "Requires an explicit RACK_TEST_VST3_PATH fixture; run native compatibility tests separately"]
    fn test_parameter_extreme_values() {
        let (scanner, info) = get_test_plugin()
            .expect("An explicit, loadable RACK_TEST_VST3_PATH fixture is required");

        let mut plugin = scanner.load(&info).expect("Plugin creation should succeed");
        plugin
            .initialize(48000.0, 512)
            .expect("Plugin initialization should succeed");

        let count = plugin.parameter_count();
        if count == 0 {
            println!("Plugin has no parameters, skipping extreme values test");
            return;
        }

        // Test extreme values (clamped by C++ layer before passing to VST3)
        plugin
            .set_parameter(0, -1000.0)
            .expect("Should handle extreme negative values");
        let value = plugin.get_parameter(0).expect("Failed to get parameter");
        assert!(
            value >= 0.0 && value <= 1.0,
            "Extreme negative value should be clamped to 0.0-1.0, got {}",
            value
        );

        plugin
            .set_parameter(0, 1000.0)
            .expect("Should handle extreme positive values");
        let value = plugin.get_parameter(0).expect("Failed to get parameter");
        assert!(
            value >= 0.0 && value <= 1.0,
            "Extreme positive value should be clamped to 0.0-1.0, got {}",
            value
        );

        // Test f32::INFINITY and f32::NEG_INFINITY
        plugin
            .set_parameter(0, f32::INFINITY)
            .expect("Should handle f32::INFINITY");
        let value = plugin.get_parameter(0).expect("Failed to get parameter");
        assert!(
            value >= 0.0 && value <= 1.0,
            "f32::INFINITY should be clamped to 0.0-1.0, got {}",
            value
        );

        plugin
            .set_parameter(0, f32::NEG_INFINITY)
            .expect("Should handle f32::NEG_INFINITY");
        let value = plugin.get_parameter(0).expect("Failed to get parameter");
        assert!(
            value >= 0.0 && value <= 1.0,
            "f32::NEG_INFINITY should be clamped to 0.0-1.0, got {}",
            value
        );
    }
}
