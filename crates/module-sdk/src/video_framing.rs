//! Typed native binding and author adapter for negotiated video framing.
use crate::{ModuleResult, NativeBinding, RuntimeClient, abi::*};
use amaterasu_media::*;
use std::{
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

pub const FRAMING_CONTRACT: &str = "amaterasu.video-framing.native/2";
pub const VIDEO_UNIT_CONTRACT: &str = "amaterasu.video-unit.native/1";
pub const VIDEO_TRANSPORT_CONTRACT: &str = "amaterasu.video-unit-transport.native/1";
pub const VIDEO_PLAN_TRANSPORT_CONTRACT: &str = "amaterasu.video-plan-transport.native/1";

/// # Safety
/// Factory implements the exact plan-transport table and outlives bindings.
pub unsafe fn register_plan_transport(
    runtime: &RuntimeClient,
    service: &str,
    factory: &NativeServiceFactory,
) -> ModuleResult<()> {
    unsafe { runtime.register_native_typed(service, VIDEO_PLAN_TRANSPORT_CONTRACT, factory) }
}

/// # Safety
/// Runtime and provider outlive the binding and all synchronous calls.
pub unsafe fn bind_plan_transport(
    runtime: &RuntimeClient,
    service: &str,
) -> ModuleResult<NativeBinding> {
    unsafe {
        runtime.bind_native_typed(
            service,
            VIDEO_PLAN_TRANSPORT_CONTRACT,
            1,
            0,
            size_of::<NegotiatedVideoPlanTransportApi>() as u32,
        )
    }
}

pub const VIDEO_PLAN_TRANSPORT_V2_CONTRACT: &str = "amaterasu.video-plan-transport.native/2";

/// # Safety
/// Factory implements the v2 plan-transport table and outlives bindings.
pub unsafe fn register_plan_transport_v2(
    runtime: &RuntimeClient,
    service: &str,
    factory: &NativeServiceFactory,
) -> ModuleResult<()> {
    unsafe { runtime.register_native_typed(service, VIDEO_PLAN_TRANSPORT_V2_CONTRACT, factory) }
}

/// # Safety
/// Runtime and provider outlive the binding and all synchronous calls.
pub unsafe fn bind_plan_transport_v2(
    runtime: &RuntimeClient,
    service: &str,
) -> ModuleResult<NativeBinding> {
    unsafe {
        runtime.bind_native_typed(
            service,
            VIDEO_PLAN_TRANSPORT_V2_CONTRACT,
            2,
            0,
            size_of::<NegotiatedVideoPlanTransportApiV2>() as u32,
        )
    }
}

/// # Safety
/// The binding must implement the negotiated video-unit contract.
pub unsafe fn timed_unit_source(binding: &NativeBinding) -> Option<&NegotiatedVideoApiV1_1> {
    let prefix = unsafe { binding.table::<NegotiatedVideoApi>() }.ok()?;
    if prefix.base.header.major != 1 || prefix.base.header.minor < 1 {
        return None;
    }
    // SAFETY: contract and version identify the tail. table checks its size.
    unsafe { binding.table::<NegotiatedVideoApiV1_1>() }.ok()
}

/// # Safety
/// The binding must implement the v2 negotiated plan transport contract.
pub unsafe fn timed_plan_transport(
    binding: &NativeBinding,
) -> Option<&NegotiatedVideoPlanTransportApiV2_1> {
    let prefix = unsafe { binding.table::<NegotiatedVideoPlanTransportApiV2>() }.ok()?;
    if prefix.base.header.major != 2 || prefix.base.header.minor < 1 {
        return None;
    }
    // SAFETY: contract and version identify the tail. table checks its size.
    unsafe { binding.table::<NegotiatedVideoPlanTransportApiV2_1>() }.ok()
}

/// Owned output is borrowed to the host only during the plan callback.
pub struct OwnedFramePlan {
    pub framed_bytes: Vec<u8>,
    pub record_starts: Vec<u8>,
    pub critical_prefix_shards: u32,
    pub blocks: Vec<VideoFecBlock>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireBudgetHint {
    pub attribute: String,
    pub minimum: u32,
    pub maximum: u32,
    pub kilobits_per_unit: u32,
}
impl WireBudgetHint {
    pub fn valid(&self) -> bool {
        self.attribute.starts_with("x-")
            && self.attribute.len() <= 128
            && self
                .attribute
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.[]".contains(&b))
            && self.minimum > 0
            && self.minimum <= self.maximum
            && self.kilobits_per_unit > 0
            && self.maximum.checked_mul(self.kilobits_per_unit).is_some()
    }
}

/// Providers authorize the stream in their own binding and implement a pure,
/// retry-safe plan operation. They may not retain the input or limits.
pub trait FramingProvider: Send + Sync + 'static {
    /// Advertise the v2.2 budget operation for the formats this provider probes.
    const WIRE_BUDGET: bool = false;

    /// Convert an agreed link budget to a rate for this framer's encoder.
    /// Implementations calculate with bounded work and without retaining state.
    fn wire_budget(
        &self,
        _principal: &str,
        _codec: EncoderFormatId,
        _framing: EncoderFormatId,
        _limits: &VideoFramingLimits,
        _request: VideoWireBudgetRequest,
    ) -> Result<u32, Status> {
        Err(MEDIA_UNSUPPORTED)
    }

    /// Optional numeric ANNOUNCE hint. Returning None declares no peer cap.
    fn wire_budget_hint(
        &self,
        _principal: &str,
        _codec: EncoderFormatId,
        _framing: EncoderFormatId,
        _limits: &VideoFramingLimits,
    ) -> Option<WireBudgetHint> {
        None
    }

    /// Default denies production advertisement until explicitly implemented.
    fn probe(
        &self,
        _principal: &str,
        _codec: EncoderFormatId,
        _framing: EncoderFormatId,
        _limits: &VideoFramingLimits,
    ) -> Result<(), Status> {
        Err(MEDIA_UNSUPPORTED)
    }
    fn plan(
        &self,
        principal: &str,
        unit: &NegotiatedVideoUnit,
        bytes: &[u8],
        limits: &VideoFramingLimits,
    ) -> Result<OwnedFramePlan, Status>;
}

pub struct Factory<P: FramingProvider> {
    pub api: NativeServiceFactory,
    provider: Arc<P>,
}
struct Binding<P: FramingProvider> {
    api: VideoFramingApiV2_3,
    provider: Arc<P>,
    principal: String,
}

impl<P: FramingProvider> Factory<P> {
    pub fn new(provider: P) -> Box<Self> {
        let mut factory = Box::new(Self {
            api: NativeServiceFactory {
                header: AbiHeader::of::<NativeServiceFactory>(),
                context: std::ptr::null_mut(),
                bind: Some(bind_factory::<P>),
            },
            provider: Arc::new(provider),
        });
        factory.api.context = (&mut *factory as *mut Self).cast();
        factory
    }
}

unsafe extern "C" fn bind_factory<P: FramingProvider>(
    context: *mut c_void,
    principal: BorrowedBytes,
    query: *const NativeInterfaceQuery,
    output: *mut *const NativeInterface,
) -> Status {
    catch_unwind(AssertUnwindSafe(|| {
        if context.is_null() || query.is_null() || output.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: runtime supplies writable output for the duration of this call.
        unsafe {
            *output = std::ptr::null();
        }
        // SAFETY: runtime supplies readable query/principal for this call.
        let query = unsafe { &*query };
        let principal = match unsafe { principal.read() }
            .ok()
            .and_then(|value| std::str::from_utf8(value).ok())
            .filter(|value| !value.is_empty() && value.len() <= 128)
        {
            Some(value) => value.to_owned(),
            None => return STATUS_INVALID_ARGUMENT,
        };
        let (minor, size) = if P::WIRE_BUDGET {
            (
                VIDEO_FRAMING_INTERFACE_MINOR,
                size_of::<VideoFramingApiV2_3>(),
            )
        } else {
            (1, size_of::<VideoFramingApiV2_1>())
        };
        if !query.header.supports::<NativeInterfaceQuery>()
            || query.interface_major != VIDEO_FRAMING_INTERFACE_MAJOR
            || query.min_minor > minor
            || query.min_size as usize > size
        {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: registered factory stays live during binding.
        let factory = unsafe { &*context.cast::<Factory<P>>() };
        let mut binding = Box::new(Binding {
            api: VideoFramingApiV2_3 {
                base: VideoFramingApiV2_2 {
                    base: VideoFramingApiV2_1 {
                        base: VideoFramingApi {
                            base: NativeInterface {
                                header: AbiHeader {
                                    size: size as u32,
                                    major: VIDEO_FRAMING_INTERFACE_MAJOR,
                                    minor,
                                },
                                context: std::ptr::null_mut(),
                                release: Some(release::<P>),
                            },
                            plan: plan::<P>,
                        },
                        probe: probe::<P>,
                    },
                    wire_budget: wire_budget::<P>,
                },
                wire_budget_hint: Some(wire_budget_hint::<P>),
            },
            provider: factory.provider.clone(),
            principal,
        });
        binding.api.base.base.base.base.context = (&mut *binding as *mut Binding<P>).cast();
        // SAFETY: runtime owns output and resulting binding.
        unsafe {
            *output = &(*Box::into_raw(binding)).api.base.base.base.base;
        }
        STATUS_OK
    }))
    .unwrap_or(STATUS_INTERNAL_ERROR)
}
unsafe extern "C" fn probe<P: FramingProvider>(
    context: *mut c_void,
    codec: *const EncoderFormatId,
    framing: *const EncoderFormatId,
    limits: *const VideoFramingLimits,
) -> Status {
    catch_unwind(AssertUnwindSafe(|| {
        if context.is_null()
            || codec.is_null()
            || framing.is_null()
            || limits.is_null()
            || !(codec as usize).is_multiple_of(align_of::<EncoderFormatId>())
            || !(framing as usize).is_multiple_of(align_of::<EncoderFormatId>())
            || !(limits as usize).is_multiple_of(align_of::<VideoFramingLimits>())
        {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: caller lends initialized descriptors during this call.
        let (binding, codec, framing, limits) =
            unsafe { (&*context.cast::<Binding<P>>(), *codec, *framing, &*limits) };
        if codec.namespace_id == 0
            || codec.value == 0
            || codec.schema == 0
            || framing.namespace_id == 0
            || framing.value == 0
            || framing.schema == 0
            || limits.size as usize != size_of::<VideoFramingLimits>()
            || limits.version != VIDEO_FRAMING_LIMITS_VERSION
        {
            return STATUS_INVALID_ARGUMENT;
        }
        match binding
            .provider
            .probe(&binding.principal, codec, framing, limits)
        {
            Ok(()) => STATUS_OK,
            Err(status) => status,
        }
    }))
    .unwrap_or(STATUS_INTERNAL_ERROR)
}
unsafe extern "C" fn wire_budget<P: FramingProvider>(
    context: *mut c_void,
    codec: *const EncoderFormatId,
    framing: *const EncoderFormatId,
    limits: *const VideoFramingLimits,
    request: *const VideoWireBudgetRequest,
    effective_bitrate: *mut u32,
) -> Status {
    catch_unwind(AssertUnwindSafe(|| {
        if !P::WIRE_BUDGET
            || context.is_null()
            || codec.is_null()
            || framing.is_null()
            || limits.is_null()
            || request.is_null()
            || effective_bitrate.is_null()
            || !codec.is_aligned()
            || !framing.is_aligned()
            || !limits.is_aligned()
            || !request.is_aligned()
            || !effective_bitrate.is_aligned()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: the caller lends initialized inputs and output for this call.
        let (binding, codec, framing, limits, request) = unsafe {
            (
                &*context.cast::<Binding<P>>(),
                *codec,
                *framing,
                &*limits,
                *request,
            )
        };
        if !request.valid()
            || limits.size as usize != size_of::<VideoFramingLimits>()
            || limits.version != VIDEO_FRAMING_LIMITS_VERSION
        {
            return STATUS_INVALID_ARGUMENT;
        }
        match binding
            .provider
            .wire_budget(&binding.principal, codec, framing, limits, request)
        {
            Ok(bitrate) if request.admits_encoder_bitrate(bitrate) => {
                // SAFETY: the caller lends a writable output through the call.
                unsafe { *effective_bitrate = bitrate };
                STATUS_OK
            }
            Ok(_) => STATUS_INVALID_ARGUMENT,
            Err(status) => status,
        }
    }))
    .unwrap_or(STATUS_INTERNAL_ERROR)
}

unsafe extern "C" fn wire_budget_hint<P: FramingProvider>(
    context: *mut c_void,
    codec: *const EncoderFormatId,
    framing: *const EncoderFormatId,
    limits: *const VideoFramingLimits,
    output: *mut VideoWireBudgetHintV1,
) -> Status {
    catch_unwind(AssertUnwindSafe(|| {
        if context.is_null()
            || codec.is_null()
            || framing.is_null()
            || limits.is_null()
            || output.is_null()
            || !codec.is_aligned()
            || !framing.is_aligned()
            || !limits.is_aligned()
            || !output.is_aligned()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        let (binding, codec, framing, limits) =
            unsafe { (&*context.cast::<Binding<P>>(), *codec, *framing, &*limits) };
        if !P::WIRE_BUDGET
            || binding
                .provider
                .probe(&binding.principal, codec, framing, limits)
                .is_err()
        {
            return MEDIA_UNSUPPORTED;
        }
        let mut value = VideoWireBudgetHintV1 {
            name_length: 0,
            minimum: 0,
            maximum: 0,
            kilobits_per_unit: 0,
            name: [0; 128],
        };
        if let Some(hint) =
            binding
                .provider
                .wire_budget_hint(&binding.principal, codec, framing, limits)
        {
            if !hint.valid() {
                return STATUS_INVALID_ARGUMENT;
            }
            value.name_length = hint.attribute.len() as u32;
            value.name[..hint.attribute.len()].copy_from_slice(hint.attribute.as_bytes());
            value.minimum = hint.minimum;
            value.maximum = hint.maximum;
            value.kilobits_per_unit = hint.kilobits_per_unit;
        }
        unsafe {
            *output = value;
        }
        STATUS_OK
    }))
    .unwrap_or(STATUS_INTERNAL_ERROR)
}

/// Returns None for v2.2 or a declared absent hint; callers can independently
/// use supports_wire_budget to distinguish legacy framers.
pub unsafe fn probe_wire_budget_hint(
    binding: &NativeBinding,
    codec: EncoderFormatId,
    framing: EncoderFormatId,
    limits: &VideoFramingLimits,
) -> ModuleResult<Option<WireBudgetHint>> {
    let prefix = unsafe { binding.table::<VideoFramingApiV2_1>()? };
    if prefix.base.base.header.minor < VIDEO_FRAMING_HINT_MINOR
        || (prefix.base.base.header.size as usize) < size_of::<VideoFramingApiV2_3>()
    {
        return Ok(None);
    }
    let api = unsafe { binding.table::<VideoFramingApiV2_3>()? };
    let mut value = VideoWireBudgetHintV1 {
        name_length: 0,
        minimum: 0,
        maximum: 0,
        kilobits_per_unit: 0,
        name: [0; 128],
    };
    let callback = api
        .wire_budget_hint
        .ok_or("missing wire budget hint callback")?;
    let status = unsafe { callback(binding.context(), &codec, &framing, limits, &mut value) };
    if status != STATUS_OK {
        return Err(format!("wire budget hint rejected ({status})"));
    }
    if value.name_length == 0 {
        return if value.minimum == 0
            && value.maximum == 0
            && value.kilobits_per_unit == 0
            && value.name.iter().all(|b| *b == 0)
        {
            Ok(None)
        } else {
            Err("invalid absent wire budget hint".into())
        };
    }
    let name = value
        .name
        .get(..value.name_length as usize)
        .ok_or("invalid hint name length")?;
    let hint = WireBudgetHint {
        attribute: std::str::from_utf8(name)
            .map_err(|_| "invalid hint name")?
            .into(),
        minimum: value.minimum,
        maximum: value.maximum,
        kilobits_per_unit: value.kilobits_per_unit,
    };
    if !hint.valid() {
        return Err("invalid wire budget hint".into());
    }
    Ok(Some(hint))
}

unsafe extern "C" fn release<P: FramingProvider>(context: *mut c_void) {
    if !context.is_null() {
        // SAFETY: runtime releases each binding once after callbacks retire.
        drop(unsafe { Box::from_raw(context.cast::<Binding<P>>()) });
    }
}
unsafe extern "C" fn plan<P: FramingProvider>(
    context: *mut c_void,
    stream: u64,
    unit: *const NegotiatedVideoUnit,
    limits: *const VideoFramingLimits,
    sink: VideoFramePlanSink,
) -> Status {
    catch_unwind(AssertUnwindSafe(|| {
        if context.is_null() || unit.is_null() || limits.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: caller supplies live descriptors and initialized unit bytes for this synchronous call.
        let (binding, unit, limits) = unsafe { (&*context.cast::<Binding<P>>(), &*unit, &*limits) };
        if unit
            .validate_for(
                stream,
                unit.generation,
                unit.offer_id,
                unit.codec,
                unit.framing,
            )
            .is_err()
            || unit.flags & VIDEO_UNIT_END_OF_STREAM != 0
        {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: validated nonempty shape; caller guarantees allocation validity.
        let bytes = unsafe { std::slice::from_raw_parts(unit.data.ptr, unit.data.len) };
        let owned = match binding
            .provider
            .plan(&binding.principal, unit, bytes, limits)
        {
            Ok(plan) => plan,
            Err(status) => return status,
        };
        if owned.blocks.len() > VIDEO_FRAME_MAX_BLOCKS {
            return STATUS_INVALID_ARGUMENT;
        }
        let mut blocks = [VideoFecBlock::default(); VIDEO_FRAME_MAX_BLOCKS];
        blocks[..owned.blocks.len()].copy_from_slice(&owned.blocks);
        let plan = VideoFramePlan {
            size: size_of::<VideoFramePlan>() as u32,
            version: 1,
            framed_bytes: BorrowedBytes::new(&owned.framed_bytes),
            record_starts: BorrowedBytes::new(&owned.record_starts),
            critical_prefix_shards: owned.critical_prefix_shards,
            block_count: owned.blocks.len() as u32,
            blocks,
        };
        // SAFETY: both plan byte buffers are owned by `owned` through this call.
        if unsafe { plan.validate(limits) }.is_err() {
            return STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: host sink and the plan remain live through the synchronous callback.
        unsafe { (sink.write)(sink.context, &plan) }
    }))
    .unwrap_or(STATUS_INTERNAL_ERROR)
}

/// # Safety
/// The registered factory remains live until registration and all bindings retire.
pub unsafe fn register<P: FramingProvider>(
    runtime: &RuntimeClient,
    service: &str,
    factory: &Factory<P>,
) -> ModuleResult<()> {
    unsafe { runtime.register_native_typed(service, FRAMING_CONTRACT, &factory.api) }
}
/// # Safety
/// The runtime remains live until all operations and the returned binding retire.
pub unsafe fn bind(runtime: &RuntimeClient, service: &str) -> ModuleResult<NativeBinding> {
    unsafe {
        runtime.bind_native_typed(
            service,
            FRAMING_CONTRACT,
            VIDEO_FRAMING_INTERFACE_MAJOR,
            0,
            size_of::<VideoFramingApi>() as u32,
        )
    }
}

/// # Safety
/// Provider and runtime outlive the binding; the probe callback obeys v2.1.
pub unsafe fn bind_with_probe(
    runtime: &RuntimeClient,
    service: &str,
) -> ModuleResult<NativeBinding> {
    unsafe {
        runtime.bind_native_typed(
            service,
            FRAMING_CONTRACT,
            VIDEO_FRAMING_INTERFACE_MAJOR,
            1,
            size_of::<VideoFramingApiV2_1>() as u32,
        )
    }
}

/// # Safety
/// The binding was acquired with the typed v2.1 framing probe contract.
pub unsafe fn supports_wire_budget(binding: &NativeBinding) -> bool {
    // SAFETY: v2.2 retains the v2.1 table as its prefix.
    unsafe { binding.table::<VideoFramingApiV2_1>() }.is_ok_and(|api| {
        let header = api.base.base.header;
        header.minor >= VIDEO_FRAMING_WIRE_BUDGET_MINOR
            && header.size as usize >= size_of::<VideoFramingApiV2_2>()
    })
}

/// # Safety
/// The caller keeps the runtime and the selected framer alive through the call.
pub unsafe fn resolve_wire_budget(
    runtime: &RuntimeClient,
    service: &str,
    codec: EncoderFormatId,
    framing: EncoderFormatId,
    limits: &VideoFramingLimits,
    request: VideoWireBudgetRequest,
) -> ModuleResult<u32> {
    let binding = unsafe {
        runtime.bind_native_typed(
            service,
            FRAMING_CONTRACT,
            VIDEO_FRAMING_INTERFACE_MAJOR,
            VIDEO_FRAMING_WIRE_BUDGET_MINOR,
            size_of::<VideoFramingApiV2_2>() as u32,
        )?
    };
    // SAFETY: the typed binding verifies the v2.2 interface layout.
    let api = unsafe { binding.table::<VideoFramingApiV2_2>()? };
    let mut bitrate = 0;
    // SAFETY: stack inputs and output remain live throughout the pure calculation.
    let status = unsafe {
        (api.wire_budget)(
            binding.context(),
            &codec,
            &framing,
            limits,
            &request,
            &mut bitrate,
        )
    };
    if status == STATUS_OK && request.admits_encoder_bitrate(bitrate) {
        Ok(bitrate)
    } else {
        Err("invalid encoder bitrate returned by the selected framer".into())
    }
}

/// # Safety
/// The registered factory implements `NegotiatedVideoApi` and outlives its bindings.
pub unsafe fn register_video(
    runtime: &RuntimeClient,
    service: &str,
    factory: &NativeServiceFactory,
) -> ModuleResult<()> {
    unsafe { runtime.register_native_typed(service, VIDEO_UNIT_CONTRACT, factory) }
}
/// # Safety
/// Runtime and provider outlive the binding and all in-flight calls.
pub unsafe fn bind_video(runtime: &RuntimeClient, service: &str) -> ModuleResult<NativeBinding> {
    unsafe {
        runtime.bind_native_typed(
            service,
            VIDEO_UNIT_CONTRACT,
            1,
            0,
            size_of::<NegotiatedVideoApi>() as u32,
        )
    }
}
/// # Safety
/// The registered factory implements `NegotiatedVideoTransportApi` and outlives its bindings.
pub unsafe fn register_transport(
    runtime: &RuntimeClient,
    service: &str,
    factory: &NativeServiceFactory,
) -> ModuleResult<()> {
    unsafe { runtime.register_native_typed(service, VIDEO_TRANSPORT_CONTRACT, factory) }
}
/// # Safety
/// Runtime and provider outlive the binding and all in-flight calls.
pub unsafe fn bind_transport(
    runtime: &RuntimeClient,
    service: &str,
) -> ModuleResult<NativeBinding> {
    unsafe {
        runtime.bind_native_typed(
            service,
            VIDEO_TRANSPORT_CONTRACT,
            1,
            0,
            size_of::<NegotiatedVideoTransportApi>() as u32,
        )
    }
}
