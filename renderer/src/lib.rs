use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

mod backdrop;
mod blend;
use color::{linear_to_srgb_unit, srgb_unit_to_linear};
mod color;
mod dpi;
mod fonts;
#[cfg(feature = "gpu-viewport")]
pub mod gpu;
mod gradient;
mod image;
mod input;
#[cfg(test)]
mod layer_cache_tests;
mod native_glass;
mod runtime;
mod scroll_state;
mod scrollbar;
pub use cssimpler_core::{ScrollDirections, ScrollState};
mod selection_geometry;
mod shadow;
mod shapes;
mod softbuffer_dither;
mod svg;
pub use svg::hit_test_vector_scene;
mod svg_preparation;
mod text_edit;
pub use selection_geometry::prepare_text_selection_backgrounds;
mod touch;
#[cfg(any(windows, test))]
mod touch_window;
pub use text_edit::text_index_at_position;
mod transform;

use self::{
    gradient::draw_background_layer,
    shadow::{
        draw_inset_shadow, draw_inset_shadow_transformed, draw_shadow, draw_shadow_effect,
        shadow_bounds, shadow_effect_bounds, text_stroke_bounds,
    },
    shapes::{
        clip_pixel_bounds, corner_radius_is_zero, draw_axis_aligned_opaque_rect,
        draw_axis_aligned_opaque_ring, draw_dashed_rounded_ring, draw_rounded_rect,
        draw_rounded_ring, inset_corner_radius, inset_layout, layout_clip, non_empty_layout_clip,
        offset_layout, rounded_rect_coverage, snap_clip_to_pixel_grid,
        transformed_dashed_rounded_ring_coverage, transformed_rounded_rect_coverage,
        transformed_rounded_ring_coverage, union_optional_bounds,
    },
    transform::{
        AffineTransform, ClipState, PerspectiveContext, node_local_transform_matrix,
        perspective_context, project_world_point, project_world_transform_matrix,
        transform_clip_rect, transform_layout_bounds,
    },
};
use cssimpler_core::{
    BackdropOcclusion, BorderLineStyle, CornerRadius, ElementInteractionState, ElementPath,
    ExtractedScene, LinearRgba, NativeMaterial, RenderKind, TextEditDecoration, TextSelectionRange,
    TransformMatrix3d, TransformStyleMode, VisualStyle, establishes_stacking_context,
    fonts::{PreparedTextLayout, TextAlign, TextStyle, layout_text_block},
    stacking_context_level,
};
use softbuffer::SoftBufferError;
use winit::error::{EventLoopError, OsError};

pub(crate) use self::color::{
    is_transparent, pack_linear_rgb, pack_rgb, pack_rgba, pack_softbuffer_rgb, pack_transparent,
    u10_to_u8_channel, unpack_alpha8, unpack_linear_rgb, unpack_rgb, unpack_rgb10,
};
pub use self::input::{
    ButtonState, EngineEvent, FrameInputCadence, InputRedrawDecision, InputRedrawPolicy,
    KeyIdentity, KeyLocation, KeyboardEvent, KeyboardModifiers, PointerButton, PointerPosition,
    ScrollDelta, TextInputEvent, ViewportEvent,
};
pub(crate) use self::softbuffer_dither::{
    to_softbuffer_rgb_blue_noise, to_softbuffer_rgb_blue_noise_with_alpha,
};
pub use self::svg_preparation::{
    VectorPreparationStats, reset_vector_preparation_stats, set_vector_preparation_probe_enabled,
    vector_preparation_probe_enabled, vector_preparation_stats,
};
#[cfg(test)]
use self::{
    shadow::cached_shadow_mask,
    shapes::{expand_corner_radius, expand_layout},
};
pub use cssimpler_core::{Color, LayoutBox, RenderNode};

const MAX_INCREMENTAL_DIRTY_REGIONS: usize = 256;
const MAX_INCREMENTAL_DIRTY_AREA_RATIO: f32 = 0.85;
const SINGLE_REGION_MAX_INCREMENTAL_DIRTY_AREA_RATIO: f32 = 0.94;
const DIRTY_BRANCH_COLLAPSE_THRESHOLD: usize = 3;
const DIRTY_BRANCH_COLLAPSE_MAX_AREA_RATIO: f32 = 1.5;
const MAX_BRANCH_COLLAPSE_AREA: f32 = 65536.0;
const MAX_BRANCH_COLLAPSE_WASTED_PIXELS: f32 = 8192.0;
const DIRTY_REGION_COALESCE_MAX_EXPANSION_RATIO: f32 = 1.35;
const DIRTY_REGION_NEARBY_GAP: f32 = 12.0;
const MAX_MERGE_WASTED_PIXELS: f32 = 16384.0;
const MAX_WASTE_TO_MIN_AREA_RATIO: f32 = 0.60;
const MAX_MERGED_DIRTY_REGION_AREA: f32 = 524288.0;
const MAX_DIMENSION_MISMATCH_RATIO: f32 = 2.5;
const MAX_SUBTREE_SURFACE_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROMOTED_SURFACE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROMOTED_SURFACE_TEMP_BYTES: usize = 8 * 1024 * 1024;
const MIN_PARALLEL_RENDER_PIXELS: usize = 640 * 480;
const MIN_PARALLEL_INCREMENTAL_PIXELS: usize = 128 * 128;
const TARGET_INCREMENTAL_PIXELS_PER_WORKER: usize = 128 * 128;
// Full-redraw selection models traversal work, not the number of tasks used to
// smooth scheduling tails. Keep that estimate conservative and stable when
// task granularity changes.
const INCREMENTAL_COST_PIXELS_PER_WORKER: usize = 200 * 200;
const INCREMENTAL_COST_JOBS_PER_WORKER: usize = 2;
// Keep damage bands small enough that a transform-heavy strip cannot become a
// 60-80 ms tail after every other worker has gone idle.
const INCREMENTAL_RENDER_ROWS_PER_JOB: usize = 32;
const FULL_REDRAW_TASKS_PER_WORKER: usize = 3;
const MIN_FULL_REDRAW_ROWS_PER_WORKER: usize = 80;
const MIN_FULL_REDRAW_ROWS_PER_TASK: usize = 32;
const MAX_RENDER_WORKERS: usize = 12;
const SCENE_TRAVERSAL_COST_PER_NODE: usize = 24;
const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(500);
const MAX_SUBTREE_SURFACE_CACHE_ENTRIES: usize = 64;
const MAX_WORKER_BUFFER_POOL_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramePaintMode {
    #[default]
    Idle,
    Full,
    Incremental,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramePaintReason {
    #[default]
    Idle,
    FullRedraw,
    DirtyRegionLimit,
    DirtyAreaLimit,
    FragmentedDamage,
    IncrementalDamage,
}

/// Vector work in the most recently completed window frame.
///
/// Duration fields are sums of elapsed measurements taken inside paint jobs.
/// Parallel jobs and dirty bands may overlap, so these values are not wall time
/// and their total can exceed `FrameTimingStats::paint_us`. They exclude
/// application geometry construction and scene preparation, are reported in
/// whole microseconds, and saturate instead of wrapping. They are zero unless
/// `timings_enabled` is true for the frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VectorFrameStats {
    /// Path paint attempts that survived bounds and coarse clipping, counted
    /// once per paint job or dirty band. This is not a count of unique paths,
    /// is not a guarantee of visible pixels, and includes attempts whose
    /// geometry fails to convert.
    pub paths_painted: usize,
    /// Whether the detailed duration fields were measured for this frame. The
    /// switch is sampled when the frame starts painting and is off by default.
    pub timings_enabled: bool,
    /// Renderer geometry to tiny-skia path conversion; excludes application
    /// vector construction.
    pub path_build_work_us: usize,
    /// Stroke outline construction in source space.
    pub stroke_work_us: usize,
    /// Source-to-screen path projection for fills and strokes.
    pub projection_work_us: usize,
    /// Coverage rasterization and color blending, including clipping.
    pub coverage_work_us: usize,
}

/// Enable or disable the detailed per-path vector clocks for subsequent window
/// frames. Disabled by default. The switch is process-wide and is sampled when
/// a frame begins painting, so it does not affect a frame already in progress.
/// Cheap work counts such as `paths_painted` and raster-layer hit/miss counts
/// are collected whether or not this is enabled.
pub fn set_vector_timing_enabled(enabled: bool) {
    svg::set_vector_timing_enabled(enabled);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameTimingStats {
    /// Last-completed-frame vector work; see [`VectorFrameStats`].
    pub vector: VectorFrameStats,
    /// First promoted raster-layer lookups in the frame that hit the cache.
    /// A second lookup repeated after waiting on another build is not counted.
    pub layer_cache_hits: usize,
    /// First lookups that missed during the frame, including layers that could
    /// not be cached; retained entries and cumulative builds are in
    /// [`layer_cache_stats`].
    pub layer_cache_misses: usize,
    pub frame_index: u64,
    pub frame_delta_us: u64,
    pub update_us: u64,
    pub scene_prep_us: u64,
    pub paint_us: u64,
    pub present_us: u64,
    pub total_us: u64,
    pub render_workers: usize,
    pub dirty_regions: usize,
    pub dirty_jobs: usize,
    pub damage_pixels: usize,
    pub painted_pixels: usize,
    pub scene_passes: usize,
    pub paint_mode: FramePaintMode,
    pub paint_reason: FramePaintReason,
    pub shadow_cache_misses: usize,
    pub shadow_raster_us: usize,
    pub shadow_draw_us: usize,
    pub text_raster_cache_misses: usize,
    pub text_raster_build_us: usize,
    pub text_effect_cache_misses: usize,
    pub text_effect_build_us: usize,
    pub worker_main_helped: usize,
    pub worker_wait_us: usize,
    pub worker_main_task_us: usize,
    pub worker_slowest_task_us: usize,
    pub viewport_width: usize,
    pub viewport_height: usize,
    pub buffer_resized: bool,
    pub transition_deferred: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PaintStats {
    pub(crate) workers: usize,
    pub(crate) dirty_regions: usize,
    pub(crate) dirty_jobs: usize,
    pub(crate) damage_pixels: usize,
    pub(crate) painted_pixels: usize,
    pub(crate) scene_passes: usize,
    pub(crate) mode: FramePaintMode,
    pub(crate) reason: FramePaintReason,
    pub(crate) damage_rects: Option<Vec<ClipRect>>,
    pub(crate) scene_bounds: Option<CachedSceneBounds>,
}

type BoxedRenderTask<'a> = Box<dyn FnOnce() + Send + 'a>;

struct WorkerPoolShared {
    state: Mutex<WorkerPoolState>,
    has_work: Condvar,
    done: Condvar,
    shutdown: AtomicBool,
    active_tasks: AtomicUsize,
    main_helped_tasks: AtomicUsize,
    main_wait_us: AtomicUsize,
    main_task_us: AtomicUsize,
    slowest_task_us: AtomicUsize,
}

struct WorkerPoolState {
    tasks: Vec<BoxedRenderTask<'static>>,
}

pub(crate) struct WorkerPool {
    threads: Vec<thread::JoinHandle<()>>,
    shared: Arc<WorkerPoolShared>,
    scope_lock: Mutex<()>,
}

static WORKER_POOL: OnceLock<WorkerPool> = OnceLock::new();

pub(crate) fn global_worker_pool() -> &'static WorkerPool {
    WORKER_POOL.get_or_init(|| {
        let worker_count = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(MAX_RENDER_WORKERS)
            .saturating_sub(1);

        WorkerPool::new(worker_count)
    })
}

impl WorkerPool {
    pub(crate) fn new(num_workers: usize) -> Self {
        let shared = Arc::new(WorkerPoolShared {
            state: Mutex::new(WorkerPoolState { tasks: Vec::new() }),
            has_work: Condvar::new(),
            done: Condvar::new(),
            shutdown: AtomicBool::new(false),
            active_tasks: AtomicUsize::new(0),
            main_helped_tasks: AtomicUsize::new(0),
            main_wait_us: AtomicUsize::new(0),
            main_task_us: AtomicUsize::new(0),
            slowest_task_us: AtomicUsize::new(0),
        });

        let mut threads = Vec::with_capacity(num_workers);
        for _ in 0..num_workers {
            let shared = Arc::clone(&shared);
            threads.push(
                thread::Builder::new()
                    .name("cssimpler-render-worker".into())
                    .spawn(move || worker_loop(shared))
                    .expect("failed to spawn persistent render worker"),
            );
        }

        Self {
            threads,
            shared,
            scope_lock: Mutex::new(()),
        }
    }

    pub(crate) fn scope<'env, F, R>(&self, f: F) -> R
    where
        F: for<'scope> FnOnce(&Scope<'scope, 'env>) -> R,
    {
        // The queue and active-task counter describe one borrowed task scope.
        // Serialize callers so concurrent renders cannot replace each other's
        // queue while workers still hold lifetime-erased task closures.
        let _scope_guard = self
            .scope_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.run_scope(f)
    }

    // A render task may already be inside this pool's scope. Never wait for
    // that same scope to finish when scheduling optional nested work.
    fn try_scope<'env>(&self, f: impl for<'scope> FnOnce(&Scope<'scope, 'env>)) -> bool {
        let Ok(_guard) = self.scope_lock.try_lock() else {
            return false;
        };
        self.run_scope(f);
        true
    }

    fn run_scope<'env, F, R>(&self, f: F) -> R
    where
        F: for<'scope> FnOnce(&Scope<'scope, 'env>) -> R,
    {
        let scope = Scope {
            shared: Arc::clone(&self.shared),
            tasks: Mutex::new(Vec::new()),
            _marker: std::marker::PhantomData,
        };
        let result = f(&scope);
        scope.join();
        result
    }

    pub(crate) fn reset_frame_stats(&self) {
        self.shared
            .main_helped_tasks
            .store(0, AtomicOrdering::Relaxed);
        self.shared.main_wait_us.store(0, AtomicOrdering::Relaxed);
        self.shared.main_task_us.store(0, AtomicOrdering::Relaxed);
        self.shared
            .slowest_task_us
            .store(0, AtomicOrdering::Relaxed);
    }

    pub(crate) fn take_frame_stats(&self) -> (usize, usize, usize, usize) {
        (
            self.shared
                .main_helped_tasks
                .swap(0, AtomicOrdering::Relaxed),
            self.shared.main_wait_us.swap(0, AtomicOrdering::Relaxed),
            self.shared.main_task_us.swap(0, AtomicOrdering::Relaxed),
            self.shared.slowest_task_us.swap(0, AtomicOrdering::Relaxed),
        )
    }
}

fn run_worker_task(
    shared: &WorkerPoolShared,
    task: BoxedRenderTask<'static>,
    on_main_thread: bool,
) {
    let task_start = Instant::now();
    task();
    let task_us = task_start.elapsed().as_micros().min(usize::MAX as u128) as usize;
    shared
        .slowest_task_us
        .fetch_max(task_us, AtomicOrdering::Relaxed);
    if on_main_thread {
        shared
            .main_task_us
            .fetch_add(task_us, AtomicOrdering::Relaxed);
    }
}

fn finish_queued_worker_task(shared: &WorkerPoolShared) {
    if shared.active_tasks.fetch_sub(1, AtomicOrdering::AcqRel) != 1 {
        return;
    }

    // Pair the final completion with the same mutex used by the waiter. This
    // prevents completion from landing between its active-count check and the
    // condvar wait, which would otherwise lose the only wakeup for the scope.
    let _state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
    shared.done.notify_all();
}

pub(crate) struct Scope<'scope, 'env: 'scope> {
    shared: Arc<WorkerPoolShared>,
    tasks: Mutex<Vec<BoxedRenderTask<'static>>>,
    _marker: std::marker::PhantomData<(&'scope (), &'env ())>,
}

impl<'scope, 'env> Scope<'scope, 'env> {
    pub(crate) fn spawn<F>(&self, task: F)
    where
        F: FnOnce() + Send + 'scope,
    {
        let collecting = svg::is_collecting();
        let boxed: BoxedRenderTask<'scope> =
            Box::new(move || svg::with_collecting(collecting, task));
        let static_task: BoxedRenderTask<'static> = unsafe { std::mem::transmute(boxed) };
        self.tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(static_task);
    }

    fn join(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if tasks.is_empty() {
            return;
        }

        let master_task = tasks.pop();
        let background_count = tasks.len();

        if background_count > 0 {
            self.shared
                .active_tasks
                .store(background_count, AtomicOrdering::Release);
            {
                let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                state.tasks = std::mem::take(&mut *tasks);
                self.shared.has_work.notify_all();
            }
        }

        drop(tasks);

        if let Some(task) = master_task {
            run_worker_task(&self.shared, task, true);
        }

        if background_count > 0 {
            loop {
                let task = {
                    let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                    loop {
                        if let Some(task) = state.tasks.pop() {
                            break Some(task);
                        }
                        if self.shared.active_tasks.load(AtomicOrdering::Acquire) == 0 {
                            break None;
                        }
                        let wait_start = Instant::now();
                        state = self
                            .shared
                            .done
                            .wait(state)
                            .unwrap_or_else(|p| p.into_inner());
                        self.shared.main_wait_us.fetch_add(
                            wait_start.elapsed().as_micros().min(usize::MAX as u128) as usize,
                            AtomicOrdering::Relaxed,
                        );
                    }
                };

                let Some(task) = task else {
                    break;
                };
                self.shared
                    .main_helped_tasks
                    .fetch_add(1, AtomicOrdering::Relaxed);
                run_worker_task(&self.shared, task, true);
                finish_queued_worker_task(&self.shared);
            }
        }
    }
}

fn worker_loop(shared: Arc<WorkerPoolShared>) {
    loop {
        let task = {
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            while state.tasks.is_empty() && !shared.shutdown.load(AtomicOrdering::Relaxed) {
                state = shared
                    .has_work
                    .wait(state)
                    .unwrap_or_else(|p| p.into_inner());
            }
            if shared.shutdown.load(AtomicOrdering::Relaxed) && state.tasks.is_empty() {
                return;
            }
            state.tasks.pop()
        };

        if let Some(task) = task {
            run_worker_task(&shared, task, false);
            finish_queued_worker_task(&shared);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum GlassRenderMode {
    Native,
    NativeWithTint,
    Fallback,
}

#[derive(Clone, Copy, Debug)]
struct DirtyRenderJob {
    clip: ClipRect,
    pixel_count: usize,
}

static FRAME_TIMING_STATS: OnceLock<Mutex<FrameTimingStats>> = OnceLock::new();
static WORKER_BUFFER_POOL: OnceLock<Mutex<Vec<Vec<u32>>>> = OnceLock::new();
static SUBTREE_SURFACE_CACHE: OnceLock<RwLock<SubtreeSurfaceCache>> = OnceLock::new();
// A cold layer can be visited by several row-band workers at once. Build once,
// bounding temporary raster memory as well as retained cache memory.
static SUBTREE_SURFACE_BUILD_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
static SUBTREE_SURFACE_CACHE_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Clone, Debug)]
struct CachedSubtreeSurface {
    source_bounds: ClipRect,
    width: usize,
    height: usize,
    // Cached surfaces use premultiplied linear RGBA so bilinear reconstruction
    // does not pull a black matte into transparent edges.
    pixels: Vec<LinearRgba>,
}

#[derive(Clone)]
struct SurfaceCacheEntry {
    surface: Arc<CachedSubtreeSurface>,
    byte_len: usize,
    last_used: u64,
}

#[derive(Default)]
struct SubtreeSurfaceCache {
    limits: LayerCacheLimits,
    next_use: u64,
    builds: usize,
    total_bytes: usize,
    last_build_surface_bytes: usize,
    last_build_temp_bytes: usize,
    surfaces: HashMap<u64, SurfaceCacheEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BufferRows {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl BufferRows {
    const fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end: if end < start { start } else { end },
        }
    }

    const fn full() -> Self {
        Self::new(0, usize::MAX)
    }

    fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    fn pixel_len(self, width: usize) -> usize {
        width.saturating_mul(self.len())
    }
}

thread_local! {
    static RENDER_BUFFER_ROWS: Cell<BufferRows> = const { Cell::new(BufferRows::full()) };
    static RENDER_ALPHA_TARGET: Cell<Option<AlphaTarget>> = const { Cell::new(None) };
}

#[derive(Clone, Copy)]
struct AlphaTarget {
    ptr: *mut u8,
    len: usize,
}

pub fn latest_frame_timing_stats() -> FrameTimingStats {
    *frame_timing_stats_store()
        .lock()
        .expect("frame timing stats mutex should not be poisoned")
}

fn record_frame_timing_stats(stats: FrameTimingStats) {
    *frame_timing_stats_store()
        .lock()
        .expect("frame timing stats mutex should not be poisoned") = stats;
}

fn frame_timing_stats_store() -> &'static Mutex<FrameTimingStats> {
    FRAME_TIMING_STATS.get_or_init(|| Mutex::new(FrameTimingStats::default()))
}

fn worker_buffer_pool() -> &'static Mutex<Vec<Vec<u32>>> {
    WORKER_BUFFER_POOL.get_or_init(|| Mutex::new(Vec::new()))
}

fn buffer_storage_bytes(capacity: usize) -> usize {
    capacity.saturating_mul(size_of::<u32>())
}

fn worker_buffer_pool_reserved_bytes(pool: &[Vec<u32>]) -> usize {
    pool.iter()
        .map(|buffer| buffer_storage_bytes(buffer.capacity()))
        .sum()
}

fn trim_worker_buffer_pool_to_budget(pool: &mut Vec<Vec<u32>>, budget_bytes: usize) {
    let mut reserved_bytes = worker_buffer_pool_reserved_bytes(pool);
    if reserved_bytes <= budget_bytes {
        return;
    }

    // Drop the largest retained buffers first so we keep reuse for common sizes.
    pool.sort_by_key(|buffer| buffer.capacity());
    while reserved_bytes > budget_bytes {
        let Some(buffer) = pool.pop() else {
            break;
        };
        reserved_bytes = reserved_bytes.saturating_sub(buffer_storage_bytes(buffer.capacity()));
    }
}

fn acquire_worker_buffers(lengths: &[usize]) -> Vec<Vec<u32>> {
    let mut pool = worker_buffer_pool()
        .lock()
        .expect("worker buffer pool mutex should not be poisoned");
    let mut buffers = Vec::with_capacity(lengths.len());
    for &len in lengths {
        let mut buffer = pool.pop().unwrap_or_default();
        buffer.resize(len, 0);
        if buffer.capacity() > len.saturating_mul(2).max(1) {
            buffer.shrink_to(len);
        }
        buffers.push(buffer);
    }
    buffers
}

fn release_worker_buffers(buffers: Vec<Vec<u32>>) {
    let mut pool = worker_buffer_pool()
        .lock()
        .expect("worker buffer pool mutex should not be poisoned");
    pool.extend(buffers);
    trim_worker_buffer_pool_to_budget(&mut pool, MAX_WORKER_BUFFER_POOL_BYTES);
}

/// Memory limits shared by automatic promoted surfaces and explicit cached layers.
/// These limits control retained pixels, not geometry or the renderer's buffer pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerCacheLimits {
    pub total_bytes: usize,
    pub layer_bytes: usize,
}

impl Default for LayerCacheLimits {
    fn default() -> Self {
        Self {
            total_bytes: MAX_SUBTREE_SURFACE_CACHE_BYTES,
            layer_bytes: MAX_PROMOTED_SURFACE_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayerCacheStats {
    /// Currently retained raster entries.
    pub entries: usize,
    /// Bytes in currently retained raster entries.
    pub bytes: usize,
    /// Cumulative successful raster builds since process start; clearing does not reset it.
    pub builds: usize,
}

/// Set application-wide layer limits, evicting entries that exceed the new limits.
/// Set either limit to zero to disable raster caching. Prefer setting once at startup.
pub fn set_layer_cache_limits(limits: LayerCacheLimits) {
    let mut cache = subtree_surface_cache()
        .write()
        .unwrap_or_else(|p| p.into_inner());
    cache.limits = LayerCacheLimits {
        total_bytes: limits.total_bytes,
        layer_bytes: limits.layer_bytes.min(limits.total_bytes),
    };
    let layer_bytes = cache.limits.layer_bytes;
    cache
        .surfaces
        .retain(|_, entry| entry.byte_len <= layer_bytes);
    cache.total_bytes = cache.surfaces.values().map(|entry| entry.byte_len).sum();
    while cache.total_bytes > cache.limits.total_bytes {
        evict_lru_subtree_surface_entry(&mut cache);
    }
}

/// Release retained layer rasters. A later paint can rebuild eligible layers.
pub fn clear_layer_cache() {
    let mut cache = subtree_surface_cache()
        .write()
        .unwrap_or_else(|p| p.into_inner());
    cache.surfaces.clear();
    cache.total_bytes = 0;
}

pub fn layer_cache_stats() -> LayerCacheStats {
    let cache = subtree_surface_cache()
        .read()
        .unwrap_or_else(|p| p.into_inner());
    LayerCacheStats {
        entries: cache.surfaces.len(),
        bytes: cache.total_bytes,
        builds: cache.builds,
    }
}

fn subtree_surface_cache() -> &'static RwLock<SubtreeSurfaceCache> {
    SUBTREE_SURFACE_CACHE.get_or_init(|| RwLock::new(SubtreeSurfaceCache::default()))
}

fn next_surface_cache_use(next_use: &mut u64) -> u64 {
    let use_index = *next_use;
    *next_use = next_use.wrapping_add(1);
    use_index
}

fn cached_subtree_surface_entry(
    cache: &mut SubtreeSurfaceCache,
    key: u64,
) -> Option<Arc<CachedSubtreeSurface>> {
    let last_used = next_surface_cache_use(&mut cache.next_use);
    let entry = cache.surfaces.get_mut(&key)?;
    entry.last_used = last_used;
    Some(entry.surface.clone())
}

fn insert_subtree_surface_entry(
    cache: &mut SubtreeSurfaceCache,
    key: u64,
    surface: Arc<CachedSubtreeSurface>,
) -> bool {
    let byte_len = subtree_surface_byte_len(surface.as_ref());
    if byte_len > cache.limits.total_bytes || byte_len > cache.limits.layer_bytes {
        return false;
    }
    while (!cache.surfaces.is_empty())
        && (cache.surfaces.len() >= MAX_SUBTREE_SURFACE_CACHE_ENTRIES
            || cache.total_bytes.saturating_add(byte_len) > cache.limits.total_bytes)
    {
        evict_lru_subtree_surface_entry(cache);
    }
    if cache.total_bytes.saturating_add(byte_len) > cache.limits.total_bytes {
        return false;
    }

    let last_used = next_surface_cache_use(&mut cache.next_use);
    cache.total_bytes = cache.total_bytes.saturating_add(byte_len);
    cache.surfaces.insert(
        key,
        SurfaceCacheEntry {
            surface,
            byte_len,
            last_used,
        },
    );
    true
}

fn evict_lru_subtree_surface_entry(cache: &mut SubtreeSurfaceCache) {
    let Some((&oldest_key, _)) = cache
        .surfaces
        .iter()
        .min_by_key(|(_, entry)| entry.last_used)
    else {
        return;
    };
    if let Some(entry) = cache.surfaces.remove(&oldest_key) {
        cache.total_bytes = cache.total_bytes.saturating_sub(entry.byte_len);
    }
}

fn neutralized_surface_root(node: &RenderNode) -> RenderNode {
    let mut node = node.clone();
    node.style.cache_layer = false;
    node.style.transform = cssimpler_core::Transform2D::default();
    node.style.perspective = None;
    node.style.transform_style = TransformStyleMode::Flat;
    node
}

fn hash_surface_subtree(node: &RenderNode) -> u64 {
    fn hash_layout(hasher: &mut DefaultHasher, layout: LayoutBox) {
        layout.x.to_bits().hash(hasher);
        layout.y.to_bits().hash(hasher);
        layout.width.to_bits().hash(hasher);
        layout.height.to_bits().hash(hasher);
    }

    fn hash_node(hasher: &mut DefaultHasher, node: &RenderNode) {
        format!("{:?}", node.kind).hash(hasher);
        hash_layout(hasher, node.layout);
        format!("{:?}", node.style).hash(hasher);
        format!("{:?}", node.text_edit).hash(hasher);
        format!("{:?}", node.content_inset).hash(hasher);
        format!("{:?}", node.scrollbars).hash(hasher);
        for child in &node.children {
            hash_node(hasher, child);
        }
    }

    let mut hasher = DefaultHasher::new();
    hash_node(&mut hasher, node);
    hasher.finish()
}

fn sample_cached_surface_bilinear(
    surface: &CachedSubtreeSurface,
    local_x: f32,
    local_y: f32,
) -> LinearRgba {
    if surface.width == 0 || surface.height == 0 {
        return LinearRgba::TRANSPARENT;
    }

    // Promoted surfaces sample transparent texels beyond the cached rectangle,
    // but because the stored colors are premultiplied this does not inject a
    // matte fringe when bilinear taps cross the edge.
    fn pixel(surface: &CachedSubtreeSurface, x: i32, y: i32) -> LinearRgba {
        if x < 0 || y < 0 || x >= surface.width as i32 || y >= surface.height as i32 {
            return LinearRgba::TRANSPARENT;
        }
        surface.pixels[y as usize * surface.width + x as usize]
    }

    let sample_x = local_x - 0.5;
    let sample_y = local_y - 0.5;
    let x0 = sample_x.floor() as i32;
    let y0 = sample_y.floor() as i32;
    let x1 = x0 + 1;
    let y1 = y0 + 1;
    let tx = sample_x - x0 as f32;
    let ty = sample_y - y0 as f32;

    let top = pixel(surface, x0, y0).lerp(pixel(surface, x1, y0), tx);
    let bottom = pixel(surface, x0, y1).lerp(pixel(surface, x1, y1), tx);
    top.lerp(bottom, ty)
}

fn extract_surface_from_mattes(
    black_buffer: &[u32],
    white_buffer: &[u32],
    source_bounds: ClipRect,
    width: usize,
    height: usize,
) -> Option<CachedSubtreeSurface> {
    let pixel_count = width.saturating_mul(height);
    if width == 0
        || height == 0
        || black_buffer.len() < pixel_count
        || white_buffer.len() < pixel_count
    {
        return None;
    }

    let mut pixels = Vec::with_capacity(pixel_count);
    for index in 0..pixel_count {
        let black = unpack_linear_rgb(black_buffer[index]);
        let white = unpack_linear_rgb(white_buffer[index]);
        let alpha_r = 1.0 - (white.r - black.r).clamp(0.0, 1.0);
        let alpha_g = 1.0 - (white.g - black.g).clamp(0.0, 1.0);
        let alpha_b = 1.0 - (white.b - black.b).clamp(0.0, 1.0);
        let alpha = ((alpha_r + alpha_g + alpha_b) / 3.0).clamp(0.0, 1.0);
        if alpha <= f32::EPSILON {
            pixels.push(LinearRgba::TRANSPARENT);
            continue;
        }

        pixels.push(LinearRgba {
            r: black.r.clamp(0.0, alpha),
            g: black.g.clamp(0.0, alpha),
            b: black.b.clamp(0.0, alpha),
            a: alpha,
        });
    }

    Some(CachedSubtreeSurface {
        source_bounds,
        width,
        height,
        pixels,
    })
}

fn snapped_surface_source_bounds(
    bounds: ClipRect,
    width: usize,
    height: usize,
) -> Option<ClipRect> {
    if bounds.x0 < 0.0 || bounds.y0 < 0.0 || bounds.x1 > width as f32 || bounds.y1 > height as f32 {
        return None;
    }
    snap_clip_to_pixel_grid(bounds, width, height)
}

fn surface_pixel_dimensions(
    source_bounds: ClipRect,
    width: usize,
    height: usize,
) -> Option<(usize, usize)> {
    let (x0, y0, x1, y1) = clip_pixel_bounds(source_bounds, width, height)?;
    let surface_width = (x1 - x0).max(0) as usize;
    let surface_height = (y1 - y0).max(0) as usize;
    (surface_width > 0 && surface_height > 0).then_some((surface_width, surface_height))
}

fn promoted_surface_storage_bytes(pixel_count: usize) -> usize {
    pixel_count.saturating_mul(size_of::<LinearRgba>())
}

fn promoted_surface_temp_bytes(pixel_count: usize) -> usize {
    pixel_count
        .saturating_mul(size_of::<u32>())
        .saturating_mul(2)
}

fn subtree_surface_byte_len(surface: &CachedSubtreeSurface) -> usize {
    promoted_surface_storage_bytes(surface.pixels.len())
}

fn translate_layout(layout: LayoutBox, dx: f32, dy: f32) -> LayoutBox {
    LayoutBox::new(layout.x + dx, layout.y + dy, layout.width, layout.height)
}

fn translated_render_subtree(node: &RenderNode, dx: f32, dy: f32) -> RenderNode {
    let mut node = node.clone();
    node.layout = translate_layout(node.layout, dx, dy);
    node.children = node
        .children
        .iter()
        .map(|child| translated_render_subtree(child, dx, dy))
        .collect();
    node
}

fn cached_promoted_surface(
    node: &RenderNode,
    width: usize,
    height: usize,
) -> Option<Arc<CachedSubtreeSurface>> {
    let surface_root = neutralized_surface_root(node);
    let key = hash_surface_subtree(&surface_root);
    {
        let mut cache = subtree_surface_cache()
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(surface) = cached_subtree_surface_entry(&mut cache, key) {
            svg::record_layer_lookup(true);
            return Some(surface);
        }
        svg::record_layer_lookup(false);
    }
    let _build_guard = SUBTREE_SURFACE_BUILD_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let limits = {
        let mut cache = subtree_surface_cache()
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(surface) = cached_subtree_surface_entry(&mut cache, key) {
            return Some(surface);
        }
        cache.limits
    };

    let mut node_count = 0;
    let surface_bounds = cache_subtree_bounds(
        &surface_root,
        TransformMatrix3d::IDENTITY,
        None,
        false,
        &mut node_count,
    );
    let source_bounds = snapped_surface_source_bounds(surface_bounds.bounds?, width, height)?;
    let (surface_width, surface_height) = surface_pixel_dimensions(source_bounds, width, height)?;
    let surface_pixel_count = surface_width.saturating_mul(surface_height);
    if surface_pixel_count == 0 {
        return None;
    }
    let surface_storage_bytes = promoted_surface_storage_bytes(surface_pixel_count);
    let temp_bytes = promoted_surface_temp_bytes(surface_pixel_count);
    let layer_budget = if node.style.cache_layer {
        limits.layer_bytes
    } else {
        limits.layer_bytes.min(MAX_PROMOTED_SURFACE_BYTES)
    };
    if surface_storage_bytes > layer_budget.min(limits.total_bytes)
        || (!node.style.cache_layer && temp_bytes > MAX_PROMOTED_SURFACE_TEMP_BYTES)
    {
        return None;
    }

    let local_surface_root =
        translated_render_subtree(&surface_root, -source_bounds.x0, -source_bounds.y0);
    let mut local_node_count = 0;
    let local_surface_bounds = cache_subtree_bounds(
        &local_surface_root,
        TransformMatrix3d::IDENTITY,
        None,
        false,
        &mut local_node_count,
    );
    let local_clip = ClipRect::full(surface_width as f32, surface_height as f32);
    let mut buffers = acquire_worker_buffers(&[surface_pixel_count, surface_pixel_count]);
    let mut white_buffer = buffers.pop().unwrap_or_default();
    let mut black_buffer = buffers.pop().unwrap_or_default();
    black_buffer.fill(pack_rgb(Color::BLACK));
    white_buffer.fill(pack_rgb(Color::WHITE));
    with_render_alpha_target(None, || {
        with_render_buffer_rows(BufferRows::full(), || {
            draw_node_with_cached_bounds_internal(
                &local_surface_root,
                &local_surface_bounds,
                &mut black_buffer,
                surface_width,
                surface_height,
                local_clip,
                Color::BLACK,
                GlassRenderMode::Fallback,
                false,
            );
            draw_node_with_cached_bounds_internal(
                &local_surface_root,
                &local_surface_bounds,
                &mut white_buffer,
                surface_width,
                surface_height,
                local_clip,
                Color::WHITE,
                GlassRenderMode::Fallback,
                false,
            );
        })
    });
    let surface = extract_surface_from_mattes(
        &black_buffer,
        &white_buffer,
        source_bounds,
        surface_width,
        surface_height,
    );
    release_worker_buffers(vec![black_buffer, white_buffer]);
    let surface = Arc::new(surface?);

    let mut cache = subtree_surface_cache()
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    cache.last_build_surface_bytes = surface_storage_bytes;
    cache.last_build_temp_bytes = temp_bytes;
    if let Some(existing) = cached_subtree_surface_entry(&mut cache, key) {
        return Some(existing);
    }
    cache.builds = cache.builds.saturating_add(1);
    if !insert_subtree_surface_entry(&mut cache, key, surface.clone()) {
        return None;
    }
    Some(surface)
}

fn draw_cached_surface_transformed(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    surface: &CachedSubtreeSurface,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_clip_rect(surface.source_bounds, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };
    let rows = current_render_buffer_rows();
    let row_start = rows.start.min(height) as i32;
    let row_end = rows.end.min(height) as i32;
    for y in y0.max(row_start)..y1.min(row_end) {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            let screen_x = x as f32 + 0.5;
            let screen_y = y as f32 + 0.5;
            if !clip_state.contains(screen_x, screen_y) {
                continue;
            }

            let (source_x, source_y) = inverse.transform_point(screen_x, screen_y);
            let local_x = source_x - surface.source_bounds.x0;
            let local_y = source_y - surface.source_bounds.y0;
            let sample = sample_cached_surface_bilinear(surface, local_x, local_y);
            if sample.a <= f32::EPSILON {
                continue;
            }
            blend_premultiplied_linear_over(buffer, local_row_start + x as usize, sample);
        }
    }
}

fn node_can_use_promoted_surface(node: &RenderNode, cached_bounds: &CachedSubtreeBounds) -> bool {
    (node.style.cache_layer
        || (matches!(node.kind, RenderKind::Container)
            && !node.style.transform.is_identity()
            && !node.children.is_empty()))
        && node.style.native_material != NativeMaterial::Glass
        && !node.style.transform.uses_depth()
        && node.style.perspective.is_none()
        && node.style.transform_style == TransformStyleMode::Flat
        && !cached_bounds.subtree_uses_mix_blend
        && !cached_bounds.subtree_uses_backdrop_blur
        && !cached_bounds.subtree_uses_backdrop_occlusion
        && !cached_bounds.subtree_uses_native_glass
        && !cached_bounds.subtree_uses_depth
        && node.scrollbars.is_none()
}

#[cfg(test)]
fn clear_subtree_surface_cache_for_tests() {
    let mut cache = subtree_surface_cache()
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    cache.limits = LayerCacheLimits::default();
    cache.next_use = 0;
    cache.builds = 0;
    cache.total_bytes = 0;
    cache.last_build_surface_bytes = 0;
    cache.last_build_temp_bytes = 0;
    cache.surfaces.clear();
}

#[cfg(test)]
fn subtree_surface_cache_builds_for_tests() -> usize {
    subtree_surface_cache()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .builds
}

#[cfg(test)]
fn subtree_surface_cache_bytes_for_tests() -> usize {
    subtree_surface_cache()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .total_bytes
}

#[cfg(test)]
fn subtree_surface_last_build_surface_bytes_for_tests() -> usize {
    subtree_surface_cache()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .last_build_surface_bytes
}

#[cfg(test)]
fn subtree_surface_last_build_temp_bytes_for_tests() -> usize {
    subtree_surface_cache()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .last_build_temp_bytes
}

#[cfg(test)]
pub(crate) fn lock_subtree_surface_cache_for_tests() -> std::sync::MutexGuard<'static, ()> {
    SUBTREE_SURFACE_CACHE_TEST_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

pub(crate) fn with_render_buffer_rows<T>(rows: BufferRows, render: impl FnOnce() -> T) -> T {
    struct RenderBufferRowsReset<'a> {
        cell: &'a Cell<BufferRows>,
        previous: BufferRows,
    }

    impl Drop for RenderBufferRowsReset<'_> {
        fn drop(&mut self) {
            self.cell.set(self.previous);
        }
    }

    RENDER_BUFFER_ROWS.with(|cell| {
        let previous = cell.replace(rows);
        let _reset = RenderBufferRowsReset { cell, previous };
        render()
    })
}

fn current_render_buffer_rows() -> BufferRows {
    RENDER_BUFFER_ROWS.with(|cell| cell.get())
}

fn with_render_alpha_target<T>(alpha: Option<&mut [u8]>, render: impl FnOnce() -> T) -> T {
    struct RenderAlphaTargetReset<'a> {
        cell: &'a Cell<Option<AlphaTarget>>,
        previous: Option<AlphaTarget>,
    }

    impl Drop for RenderAlphaTargetReset<'_> {
        fn drop(&mut self) {
            self.cell.set(self.previous);
        }
    }

    RENDER_ALPHA_TARGET.with(|cell| {
        let previous = cell.replace(alpha.map(|alpha| AlphaTarget {
            ptr: alpha.as_mut_ptr(),
            len: alpha.len(),
        }));
        let _reset = RenderAlphaTargetReset { cell, previous };
        render()
    })
}

fn current_alpha_at(index: usize) -> Option<u8> {
    RENDER_ALPHA_TARGET.with(|target| {
        let target = target.get()?;
        (index < target.len).then(|| unsafe { *target.ptr.add(index) })
    })
}

fn render_alpha_target_active() -> bool {
    RENDER_ALPHA_TARGET.with(|target| target.get().is_some())
}

fn set_current_alpha_at(index: usize, alpha: u8) {
    RENDER_ALPHA_TARGET.with(|target| {
        let Some(target) = target.get() else {
            return;
        };
        if index < target.len {
            unsafe {
                *target.ptr.add(index) = alpha;
            }
        }
    });
}

pub(crate) fn fill_current_alpha_span(start: usize, len: usize, alpha: u8) {
    RENDER_ALPHA_TARGET.with(|target| {
        let Some(target) = target.get() else {
            return;
        };
        if start >= target.len {
            return;
        }
        let end = start.saturating_add(len).min(target.len);
        unsafe {
            std::slice::from_raw_parts_mut(target.ptr.add(start), end - start).fill(alpha);
        }
    });
}

fn dirty_job_group_rows(jobs: &[DirtyRenderJob]) -> Option<BufferRows> {
    let first = jobs.first()?;
    let mut start = first.clip.y0.max(0.0) as usize;
    let mut end = first.clip.y1.max(0.0) as usize;
    for job in jobs.iter().skip(1) {
        start = start.min(job.clip.y0.max(0.0) as usize);
        end = end.max(job.clip.y1.max(0.0) as usize);
    }
    (start < end).then_some(BufferRows::new(start, end))
}

#[cfg(test)]
fn dirty_job_group_clip(jobs: &[DirtyRenderJob]) -> Option<ClipRect> {
    let mut clip = jobs.first()?.clip;
    for job in jobs.iter().skip(1) {
        clip = clip.union(job.clip);
    }
    Some(clip)
}

#[cfg(test)]
fn clear_shadow_mask_cache_for_tests() {
    shadow::clear_shadow_mask_cache_for_tests();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub frame_index: u64,
    pub delta: Duration,
}

impl FrameInfo {
    /// Returns the same logical frame without advancing elapsed-time consumers again.
    pub(crate) const fn follow_up(self) -> Self {
        Self {
            frame_index: self.frame_index,
            delta: Duration::ZERO,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewportSize {
    pub width: usize,
    pub height: usize,
}

impl ViewportSize {
    pub const fn new(width: usize, height: usize) -> Self {
        Self {
            width: if width == 0 { 1 } else { width },
            height: if height == 0 { 1 } else { height },
        }
    }
}

impl Default for ViewportSize {
    fn default() -> Self {
        Self::new(1, 1)
    }
}

fn drawable_viewport_size(width: usize, height: usize) -> Option<ViewportSize> {
    if width == 0 || height == 0 {
        None
    } else {
        Some(ViewportSize::new(width, height))
    }
}

#[derive(Clone, Debug)]
pub struct WindowConfig {
    pub title: String,
    pub width: usize,
    pub height: usize,
    pub clear_color: Color,
    pub frame_time: Duration,
    pub middle_button_auto_scroll: bool,
    pub glass_capable: bool,
    pub decorations: bool,
    /// Height of the draggable strip at the top of the client area, in logical pixels.
    pub drag_region_height: f32,
    /// Width of the client-area resize border, in logical pixels (zero disables it).
    pub resize_border_width: f32,
}

impl WindowConfig {
    pub fn new(title: impl Into<String>, width: usize, height: usize) -> Self {
        Self {
            title: title.into(),
            width,
            height,
            clear_color: Color::rgb(248, 250, 252),
            frame_time: Duration::from_millis(16),
            middle_button_auto_scroll: true,
            glass_capable: false,
            decorations: true,
            drag_region_height: 0.0,
            resize_border_width: 0.0,
        }
    }

    pub fn with_glass_capable(mut self, glass_capable: bool) -> Self {
        self.glass_capable = glass_capable;
        self
    }

    pub fn with_decorations(mut self, decorations: bool) -> Self {
        self.decorations = decorations;
        self
    }

    pub fn with_drag_region_height(mut self, height: f32) -> Self {
        self.drag_region_height = height.max(0.0);
        self
    }

    pub fn with_resize_border_width(mut self, width: f32) -> Self {
        self.resize_border_width = width.max(0.0);
        self
    }
}

#[derive(Debug)]
pub enum RendererError {
    EventLoop(String),
    Window(String),
    Surface(String),
}

impl Display for RendererError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventLoop(source) => write!(f, "renderer event loop error: {source}"),
            Self::Window(source) => write!(f, "renderer window error: {source}"),
            Self::Surface(source) => write!(f, "renderer surface error: {source}"),
        }
    }
}

impl Error for RendererError {}

impl From<EventLoopError> for RendererError {
    fn from(value: EventLoopError) -> Self {
        Self::EventLoop(value.to_string())
    }
}

impl From<OsError> for RendererError {
    fn from(value: OsError) -> Self {
        Self::Window(value.to_string())
    }
}

impl From<SoftBufferError> for RendererError {
    fn from(value: SoftBufferError) -> Self {
        Self::Surface(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, RendererError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RedrawSchedule {
    EveryFrame,
    #[default]
    OnInvalidation,
}

pub trait SceneProvider {
    /// Install a thread-safe callback that wakes an idle runtime for new work.
    fn install_wake(&mut self, _wake: std::sync::Arc<dyn Fn() + Send + Sync>) {}

    /// Install the wake callback for frame-aligned background updates.
    fn install_update_wake(&mut self, _wake: std::sync::Arc<dyn Fn() + Send + Sync>) {}

    /// Return a one-shot deadline for the next update, or `None` to wait for input.
    fn next_update_at(&self) -> Option<Instant> {
        None
    }

    /// Opt in to notifications when native scroll directions change.
    fn tracks_scroll_state(&self) -> bool {
        false
    }

    /// Receive the post-input scroll snapshot before painting the frame.
    /// Return true to schedule a follow-up update that uses the new state.
    fn set_scroll_state(&mut self, _scroll_state: &[ScrollState]) -> bool {
        false
    }

    /// Transfer optional native GPU viewport registrations to the window runtime.
    #[cfg(feature = "gpu-viewport")]
    fn take_gpu_viewports(&mut self) -> gpu::GpuViewportRegistry {
        gpu::GpuViewportRegistry::default()
    }

    #[cfg(feature = "gpu-viewport")]
    fn handle_application_event(&mut self, _event: &EngineEvent) -> bool {
        false
    }

    #[cfg(feature = "gpu-viewport")]
    fn handle_ui_event(&mut self, event: &EngineEvent) -> bool {
        self.handle_engine_event(event)
    }

    #[cfg(feature = "gpu-viewport")]
    fn focus_gpu_viewport(&mut self) -> bool {
        false
    }

    /// Return false to defer a window close (for example, while confirming a draft).
    fn can_close(&mut self) -> bool {
        true
    }
    /// Allows a deferred close to complete after an application update.
    fn wants_close(&self) -> bool {
        false
    }

    fn update(&mut self, frame: FrameInfo);

    fn scene(&self) -> &[RenderNode];

    fn set_viewport(&mut self, viewport: ViewportSize) {
        let _ = viewport;
    }

    fn capture_scene(&mut self) -> Vec<RenderNode> {
        self.scene().to_vec()
    }

    fn set_element_interaction(&mut self, interaction: ElementInteractionState) -> bool {
        let _ = interaction;
        false
    }

    fn handle_engine_event(&mut self, event: &EngineEvent) -> bool {
        let _ = event;
        false
    }

    fn redraw_schedule(&self) -> RedrawSchedule {
        RedrawSchedule::OnInvalidation
    }

    /// Opt in to coalescing pointer-motion and wheel paints to the frame cadence.
    /// Raw events still reach [`SceneProvider::handle_engine_event`] immediately;
    /// only the paints they request are delayed to the next frame boundary.
    fn input_redraw_policy(&self) -> InputRedrawPolicy {
        InputRedrawPolicy::Immediate
    }

    fn needs_redraw(&self) -> bool {
        false
    }

    fn transition_active(&self) -> bool {
        false
    }

    fn transition_is_zero_progress(&self) -> bool {
        false
    }
}

struct ClosureSceneProvider<F> {
    render_scene: F,
    scene: Vec<RenderNode>,
}

impl<F> ClosureSceneProvider<F> {
    fn new(render_scene: F) -> Self {
        Self {
            render_scene,
            scene: Vec::new(),
        }
    }
}

struct ViewportClosureSceneProvider<F> {
    render_scene: F,
    scene: Vec<RenderNode>,
    viewport: ViewportSize,
}

impl<F> ViewportClosureSceneProvider<F> {
    fn new(render_scene: F) -> Self {
        Self {
            render_scene,
            scene: Vec::new(),
            viewport: ViewportSize::default(),
        }
    }
}

impl<F> SceneProvider for ClosureSceneProvider<F>
where
    F: FnMut(FrameInfo) -> Vec<RenderNode>,
{
    fn update(&mut self, frame: FrameInfo) {
        self.scene = (self.render_scene)(frame);
    }

    fn scene(&self) -> &[RenderNode] {
        &self.scene
    }

    fn capture_scene(&mut self) -> Vec<RenderNode> {
        std::mem::take(&mut self.scene)
    }

    fn redraw_schedule(&self) -> RedrawSchedule {
        RedrawSchedule::EveryFrame
    }

    fn needs_redraw(&self) -> bool {
        true
    }
}

impl<F> SceneProvider for ViewportClosureSceneProvider<F>
where
    F: FnMut(FrameInfo, ViewportSize) -> Vec<RenderNode>,
{
    fn update(&mut self, frame: FrameInfo) {
        self.scene = (self.render_scene)(frame, self.viewport);
    }

    fn scene(&self) -> &[RenderNode] {
        &self.scene
    }

    fn set_viewport(&mut self, viewport: ViewportSize) {
        self.viewport = viewport;
    }

    fn capture_scene(&mut self) -> Vec<RenderNode> {
        std::mem::take(&mut self.scene)
    }

    fn redraw_schedule(&self) -> RedrawSchedule {
        RedrawSchedule::EveryFrame
    }

    fn needs_redraw(&self) -> bool {
        true
    }
}

pub fn run<F>(config: WindowConfig, render_scene: F) -> Result<()>
where
    F: FnMut(FrameInfo) -> Vec<RenderNode>,
{
    run_with_scene_provider(config, ClosureSceneProvider::new(render_scene))
}

pub fn run_with_viewport<F>(config: WindowConfig, render_scene: F) -> Result<()>
where
    F: FnMut(FrameInfo, ViewportSize) -> Vec<RenderNode>,
{
    run_with_scene_provider(config, ViewportClosureSceneProvider::new(render_scene))
}

pub fn run_with_scene_provider<P>(config: WindowConfig, scene_provider: P) -> Result<()>
where
    P: SceneProvider,
{
    runtime::run_with_scene_provider(config, scene_provider)
    /*
    let startup_begin = Instant::now();
    let initial_viewport = ViewportSize::new(config.width, config.height);
    scene_provider.set_viewport(initial_viewport);
    scene_provider.update(FrameInfo {
        frame_index: 0,
        delta: Duration::ZERO,
    });
    let mut initial_scene = scene_provider.capture_scene();
    let mut scrollbar_controller = scrollbar::ScrollbarController::default();
    scrollbar_controller.apply_to_scene(&mut initial_scene);
    let initial_indicator = scrollbar_controller.auto_scroll_indicator();

    let mut window = Window::new(&config.title, config.width, config.height, window_options())?;
    window.set_target_fps(frame_time_to_fps(config.frame_time));

    let mut buffer_width = config.width.max(1);
    let mut buffer_height = config.height.max(1);
    let mut buffer = vec![pack_rgb(config.clear_color); buffer_width * buffer_height];
    let initial_paint_start = Instant::now();
    let initial_paint_stats = render_to_buffer_internal(
        &initial_scene,
        &mut buffer,
        buffer_width,
        buffer_height,
        config.clear_color,
    );
    let initial_paint_us = duration_to_us(initial_paint_start.elapsed());
    if let Some(indicator) = initial_indicator {
        scrollbar::draw_auto_scroll_indicator(indicator, &mut buffer, buffer_width, buffer_height);
    }
    let initial_present_start = Instant::now();
    window.update_with_buffer(&buffer, buffer_width, buffer_height)?;
    let initial_present_us = duration_to_us(initial_present_start.elapsed());
    record_frame_timing_stats(FrameTimingStats {
        paint_us: initial_paint_us,
        present_us: initial_present_us,
        total_us: duration_to_us(startup_begin.elapsed()),
        render_workers: initial_paint_stats.workers,
        dirty_regions: initial_paint_stats.dirty_regions,
        dirty_jobs: initial_paint_stats.dirty_jobs,
        damage_pixels: initial_paint_stats.damage_pixels,
        painted_pixels: initial_paint_stats.painted_pixels,
        scene_passes: initial_paint_stats.scene_passes,
        paint_mode: initial_paint_stats.mode,
        paint_reason: initial_paint_stats.reason,
        ..FrameTimingStats::default()
    });

    let mut last_frame = Instant::now();
    let mut frame_index = 1_u64;
    let mut previous_left_down = false;
    let mut previous_right_down = false;
    let mut previous_middle_down = false;
    let mut previous_mouse_position = None;
    let mut suppress_left_pointer_until_release = false;
    let mut left_press_target: Option<ElementPath> = None;
    let mut last_click: Option<(Instant, ElementPath)> = None;
    let mut element_interaction = ElementInteractionState::default();
    let mut previous_presented_scene: Option<Vec<RenderNode>> = Some(initial_scene);
    let mut previous_presented_indicator: Option<scrollbar::AutoScrollIndicator> =
        initial_indicator;

    while window.is_open() && !window.is_key_down(Key::Escape) {
        let frame_begin = Instant::now();
        let now = Instant::now();
        let delta = now.saturating_duration_since(last_frame);
        last_frame = now;
        let mut frame_stats = FrameTimingStats {
            frame_index,
            frame_delta_us: duration_to_us(delta),
            ..FrameTimingStats::default()
        };

        let left_down = window.get_mouse_down(MouseButton::Left);
        let right_down = window.get_mouse_down(MouseButton::Right);
        let middle_down = window.get_mouse_down(MouseButton::Middle);
        let suppress_pointer_for_system_drag = should_suspend_updates(
            left_down,
            window.is_key_down(Key::LeftSuper),
            window.is_key_down(Key::RightSuper),
        );
        if suppress_pointer_for_system_drag {
            suppress_left_pointer_until_release = true;
        } else if !left_down {
            suppress_left_pointer_until_release = false;
        }

        let interactive_left_down =
            left_down && !suppress_pointer_for_system_drag && !suppress_left_pointer_until_release;

        let (window_width, window_height) = window.get_size();
        let Some(viewport) = drawable_viewport_size(window_width, window_height) else {
            let _ = scrollbar_controller.cancel_middle_button_auto_scroll();
            suppress_left_pointer_until_release = false;
            previous_left_down = false;
            previous_right_down = false;
            previous_middle_down = false;
            previous_mouse_position = None;
            left_press_target = None;
            window.update();
            continue;
        };
        scene_provider.set_viewport(viewport);
        let frame = FrameInfo { frame_index, delta };
        let update_start = Instant::now();
        scene_provider.update(frame);
        frame_stats.update_us += duration_to_us(update_start.elapsed());

        let scene_prep_start = Instant::now();
        let mut scene = scene_provider.capture_scene();
        scrollbar_controller.apply_to_scene(&mut scene);
        let mouse_position = window.get_mouse_pos(MouseMode::Clamp);
        let previous_hovered = element_interaction.hovered.clone();
        let click_started = interactive_left_down && !previous_left_down;
        let right_press_started = right_down && !previous_right_down;
        let middle_click_started = middle_down && !previous_middle_down;
        let auto_scroll_canceled_click =
            click_started && scrollbar_controller.cancel_middle_button_auto_scroll();
        if config.middle_button_auto_scroll {
            if middle_click_started {
                let _ =
                    scrollbar_controller.toggle_middle_button_auto_scroll(&scene, mouse_position);
            }
        } else {
            let _ = scrollbar_controller.cancel_middle_button_auto_scroll();
        }
        let _ =
            scrollbar_controller.step_middle_button_auto_scroll(&mut scene, mouse_position, delta);
        scrollbar_controller.handle_wheel(&mut scene, mouse_position, window.get_scroll_wheel());
        let scrollbar_consumed_click = scrollbar_controller.handle_pointer(
            &mut scene,
            mouse_position,
            interactive_left_down,
            click_started,
        );
        let normal_click_started =
            click_started && !auto_scroll_canceled_click && !scrollbar_consumed_click;
        settle_element_interaction(
            &mut scene_provider,
            frame,
            &mut scene,
            &mut scrollbar_controller,
            mouse_position,
            interactive_left_down,
            normal_click_started,
            &mut element_interaction,
        );

        let current_hovered = element_interaction.hovered.clone();
        let mouse_moved = mouse_position != previous_mouse_position;
        let mut event_triggered_rerender = dispatch_hover_transition_events(
            &scene,
            previous_hovered.as_ref(),
            current_hovered.as_ref(),
        );

        if mouse_moved && let Some((mouse_x, mouse_y)) = mouse_position {
            event_triggered_rerender |=
                dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::MouseMove);
        }

        if normal_click_started {
            left_press_target = current_hovered.clone();
            if let Some((mouse_x, mouse_y)) = mouse_position {
                event_triggered_rerender |=
                    dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::MouseDown);
            }
        } else if click_started {
            left_press_target = None;
        }

        if previous_left_down && !interactive_left_down {
            if let Some((mouse_x, mouse_y)) = mouse_position {
                event_triggered_rerender |=
                    dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::MouseUp);
            }

            let release_target = current_hovered.clone();
            if let Some(click_target) = left_press_target.take() {
                if release_target.as_ref() == Some(&click_target) {
                    if let Some((mouse_x, mouse_y)) = mouse_position {
                        event_triggered_rerender |=
                            dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::Click);
                        let is_double_click =
                            last_click
                                .as_ref()
                                .is_some_and(|(instant, previous_target)| {
                                    *previous_target == click_target
                                        && now.saturating_duration_since(*instant)
                                            <= DOUBLE_CLICK_THRESHOLD
                                });
                        if is_double_click {
                            event_triggered_rerender |= dispatch_mouse_event(
                                &scene,
                                mouse_x,
                                mouse_y,
                                MouseEventKind::DblClick,
                            );
                        }
                    }
                    last_click = Some((now, click_target));
                } else {
                    last_click = None;
                }
            }
        }

        if right_press_started && let Some((mouse_x, mouse_y)) = mouse_position {
            event_triggered_rerender |=
                dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::MouseDown);
            event_triggered_rerender |=
                dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::ContextMenu);
        }

        if previous_right_down
            && !right_down
            && let Some((mouse_x, mouse_y)) = mouse_position
        {
            event_triggered_rerender |=
                dispatch_mouse_event(&scene, mouse_x, mouse_y, MouseEventKind::MouseUp);
        }

        if event_triggered_rerender {
            let rerender_start = Instant::now();
            scene_provider.update(frame.follow_up());
            frame_stats.update_us += duration_to_us(rerender_start.elapsed());
            scene = scene_provider.capture_scene();
            scrollbar_controller.apply_to_scene(&mut scene);
            scrollbar_controller.handle_pointer(
                &mut scene,
                mouse_position,
                interactive_left_down,
                false,
            );
            settle_element_interaction(
                &mut scene_provider,
                frame,
                &mut scene,
                &mut scrollbar_controller,
                mouse_position,
                interactive_left_down,
                false,
                &mut element_interaction,
            );
        }
        frame_stats.scene_prep_us = duration_to_us(scene_prep_start.elapsed());

        let auto_scroll_indicator = scrollbar_controller.auto_scroll_indicator();

        let resized = buffer_width != viewport.width || buffer_height != viewport.height;
        resize_buffer(
            &mut buffer,
            &mut buffer_width,
            &mut buffer_height,
            viewport.width,
            viewport.height,
            config.clear_color,
        );
        if should_present_frame(
            previous_presented_scene.as_deref(),
            &scene,
            previous_presented_indicator,
            auto_scroll_indicator,
            resized,
        ) {
            let paint_start = Instant::now();
            let paint_stats = if resized {
                render_to_buffer_internal(
                    &scene,
                    &mut buffer,
                    buffer_width,
                    buffer_height,
                    config.clear_color,
                )
            } else if let Some(previous_scene) = previous_presented_scene.as_deref() {
                render_scene_update_internal(
                    previous_scene,
                    &scene,
                    &mut buffer,
                    buffer_width,
                    buffer_height,
                    config.clear_color,
                )
            } else {
                render_to_buffer_internal(
                    &scene,
                    &mut buffer,
                    buffer_width,
                    buffer_height,
                    config.clear_color,
                )
            };
            frame_stats.paint_us = duration_to_us(paint_start.elapsed());
            frame_stats.render_workers = paint_stats.workers;
            frame_stats.dirty_regions = paint_stats.dirty_regions;
            frame_stats.dirty_jobs = paint_stats.dirty_jobs;
            frame_stats.damage_pixels = paint_stats.damage_pixels;
            frame_stats.painted_pixels = paint_stats.painted_pixels;
            frame_stats.scene_passes = paint_stats.scene_passes;
            frame_stats.paint_mode = paint_stats.mode;
            frame_stats.paint_reason = paint_stats.reason;

            let present_start = Instant::now();
            redraw_auto_scroll_indicator_regions(
                previous_presented_indicator,
                auto_scroll_indicator,
                &scene,
                &mut buffer,
                buffer_width,
                buffer_height,
                config.clear_color,
            );
            window.update_with_buffer(&buffer, buffer_width, buffer_height)?;
            frame_stats.present_us = duration_to_us(present_start.elapsed());
            previous_presented_scene = Some(scene);
            previous_presented_indicator = auto_scroll_indicator;
        } else {
            let present_start = Instant::now();
            window.update();
            frame_stats.present_us = duration_to_us(present_start.elapsed());
        }

        previous_left_down = interactive_left_down;
        previous_right_down = right_down;
        previous_middle_down = middle_down;
        previous_mouse_position = mouse_position;
        frame_stats.total_us = duration_to_us(frame_begin.elapsed());
        record_frame_timing_stats(frame_stats);
        frame_index += 1;
    }

    */
}

pub fn set_system_drag_override(active: bool) {
    runtime::set_system_drag_override(active);
}

pub fn render_to_buffer(
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
) {
    let _ = render_to_buffer_internal_with_cached_bounds(
        scene,
        None,
        buffer,
        width,
        height,
        clear_color,
        GlassRenderMode::Fallback,
        None,
    );
}

/// Render a logical scene into a physical-pixel buffer at `scale_factor`.
/// Layout and hit testing remain in logical CSS pixels.
pub fn render_to_buffer_at_scale(
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    scale_factor: f32,
) {
    let scene = dpi::device_scene(scene.to_vec(), scale_factor);
    render_to_buffer(&scene, buffer, width, height, clear_color);
}

/// Unpack a 10-bit packed RGB pixel and 2-bit or optional 8-bit alpha into RGBA8 bytes.
pub fn unpack_rgba8(pixel: u32, alpha_override: Option<u8>) -> [u8; 4] {
    let (r, g, b) = unpack_rgb10(pixel);
    [
        u10_to_u8_channel(r),
        u10_to_u8_channel(g),
        u10_to_u8_channel(b),
        alpha_override.unwrap_or_else(|| unpack_alpha8(pixel)),
    ]
}

/// Render a logical scene into an 8-bit RGBA pixel slice (`width * height * 4` bytes).
/// Unpainted or transparent regions retain `clear_color.a` (or 0 when clear_color has alpha 0).
pub fn render_to_rgba8(
    scene: &[RenderNode],
    rgba_out: &mut [u8],
    width: usize,
    height: usize,
    clear_color: Color,
) {
    let pixel_count = width
        .checked_mul(height)
        .expect("render dimensions overflow");
    assert_eq!(
        rgba_out.len(),
        pixel_count * 4,
        "rgba_out buffer length must match width * height * 4"
    );

    let mut color_buffer = vec![pack_rgba(clear_color); pixel_count];
    let mut alpha_buffer = vec![clear_color.a; pixel_count];

    let _ = render_to_buffer_internal_from_roots_with_alpha(
        scene,
        &mut color_buffer,
        width,
        height,
        clear_color,
        GlassRenderMode::Fallback,
        Some(&mut alpha_buffer),
    );

    for (out_pixel, (&pixel, &alpha)) in rgba_out
        .chunks_exact_mut(4)
        .zip(color_buffer.iter().zip(alpha_buffer.iter()))
    {
        out_pixel.copy_from_slice(&unpack_rgba8(pixel, Some(alpha)));
    }
}

/// Render a logical scene into an 8-bit RGBA pixel slice at `scale_factor`.
/// Layout and hit testing remain in logical CSS pixels.
pub fn render_to_rgba8_at_scale(
    scene: &[RenderNode],
    rgba_out: &mut [u8],
    width: usize,
    height: usize,
    clear_color: Color,
    scale_factor: f32,
) {
    let scene = dpi::device_scene(scene.to_vec(), scale_factor);
    render_to_rgba8(&scene, rgba_out, width, height, clear_color);
}

/// Recursively search a `RenderNode` tree for an element matching `id` (with or without `#` prefix),
/// returning its layout box.
pub fn find_element_bounds_by_id(scene: &[RenderNode], id: &str) -> Option<LayoutBox> {
    let normalized_query = id.strip_prefix('#').unwrap_or(id);
    fn find_in_node(node: &RenderNode, normalized_query: &str) -> Option<LayoutBox> {
        if let Some(ref elem_id) = node.element_id {
            let normalized_elem = elem_id.strip_prefix('#').unwrap_or(elem_id);
            if normalized_elem == normalized_query {
                return Some(node.layout);
            }
        }
        for child in &node.children {
            if let Some(bounds) = find_in_node(child, normalized_query) {
                return Some(bounds);
            }
        }
        None
    }
    scene
        .iter()
        .find_map(|node| find_in_node(node, normalized_query))
}

#[cfg_attr(not(test), allow(dead_code))]
fn render_to_buffer_internal(
    scene: &ExtractedScene,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
) -> PaintStats {
    render_to_buffer_internal_from_roots(
        &scene.roots,
        buffer,
        width,
        height,
        clear_color,
        glass_mode,
    )
}

fn render_to_buffer_internal_from_roots(
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
) -> PaintStats {
    render_to_buffer_internal_from_roots_with_alpha(
        scene,
        buffer,
        width,
        height,
        clear_color,
        glass_mode,
        None,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn render_to_buffer_internal_with_alpha(
    scene: &ExtractedScene,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    alpha_buffer: Option<&mut [u8]>,
) -> PaintStats {
    render_to_buffer_internal_from_roots_with_alpha(
        &scene.roots,
        buffer,
        width,
        height,
        clear_color,
        glass_mode,
        alpha_buffer,
    )
}

fn render_to_buffer_internal_from_roots_with_alpha(
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    alpha_buffer: Option<&mut [u8]>,
) -> PaintStats {
    render_to_buffer_internal_with_cached_bounds(
        scene,
        None,
        buffer,
        width,
        height,
        clear_color,
        glass_mode,
        alpha_buffer,
    )
}

fn render_to_buffer_internal_with_cached_bounds(
    scene: &[RenderNode],
    cached_bounds: Option<&CachedSceneBounds>,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    mut alpha_buffer: Option<&mut [u8]>,
) -> PaintStats {
    debug_assert!(
        alpha_buffer
            .as_ref()
            .is_none_or(|alpha| alpha.len() == buffer.len())
    );
    let owned_bounds;
    let cached_bounds = if let Some(cached_bounds) = cached_bounds {
        cached_bounds
    } else {
        owned_bounds = cache_scene_subtree_bounds(scene);
        &owned_bounds
    };
    let full_clip = ClipRect::full(width as f32, height as f32);
    let worker_count =
        if cached_bounds_have_visible_backdrop_blur(scene, &cached_bounds.roots, full_clip) {
            1
        } else {
            full_redraw_worker_count(width, height)
        };
    let scene_passes = if worker_count <= 1 {
        render_to_buffer_serial(
            scene,
            &cached_bounds.roots,
            buffer,
            width,
            height,
            clear_color,
            glass_mode,
            alpha_buffer.as_deref_mut(),
        );
        1
    } else {
        render_to_buffer_parallel(
            scene,
            cached_bounds,
            buffer,
            width,
            height,
            clear_color,
            worker_count,
            glass_mode,
            alpha_buffer.as_deref_mut(),
        )
    };

    PaintStats {
        workers: worker_count.max(1),
        dirty_regions: 0,
        dirty_jobs: 0,
        damage_pixels: width.saturating_mul(height),
        painted_pixels: width.saturating_mul(height),
        scene_passes,
        mode: FramePaintMode::Full,
        reason: FramePaintReason::FullRedraw,
        damage_rects: None,
        scene_bounds: Some(cached_bounds.clone()),
    }
}

fn render_to_buffer_serial(
    scene: &[RenderNode],
    cached_bounds: &[CachedSubtreeBounds],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    alpha_buffer: Option<&mut [u8]>,
) {
    with_render_alpha_target(alpha_buffer, || {
        buffer.fill(pack_rgba(clear_color));
        fill_current_alpha_span(0, buffer.len(), clear_color.a);
        let clip = ClipRect::full(width as f32, height as f32);

        for index in sorted_scene_indices(scene) {
            let node = &scene[index];
            let cached_bounds = &cached_bounds[index];
            draw_node_with_cached_bounds(
                node,
                cached_bounds,
                buffer,
                width,
                height,
                clip,
                clear_color,
                glass_mode,
            );
        }
    });
}

fn render_to_buffer_parallel(
    scene: &[RenderNode],
    cached_bounds: &CachedSceneBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    worker_count: usize,
    glass_mode: GlassRenderMode,
    mut alpha_buffer: Option<&mut [u8]>,
) -> usize {
    let expected_pixel_count = width
        .checked_mul(height)
        .expect("parallel render dimensions should fit in usize");
    assert_eq!(
        buffer.len(),
        expected_pixel_count,
        "parallel render buffer length must match width * height"
    );
    if let Some(alpha_buffer) = alpha_buffer.as_deref() {
        assert_eq!(
            alpha_buffer.len(),
            expected_pixel_count,
            "parallel alpha buffer length must match width * height"
        );
    }

    let clear = pack_rgba(clear_color);
    // More tasks than execution threads keep a single effect-heavy row band
    // from becoming the tail of the whole frame. This also leaves queued work
    // for the calling thread to steal after it finishes its first band.
    let band_count = full_redraw_task_count(height, worker_count);
    let rows_per_task = height.div_ceil(band_count);
    let pixels_per_band = rows_per_task.saturating_mul(width).max(1);
    let bands = (0..height)
        .step_by(rows_per_task)
        .map(|row_start| BufferRows::new(row_start, (row_start + rows_per_task).min(height)))
        .collect::<Vec<_>>();
    let band_root_indices = bands
        .iter()
        .map(|rows| {
            root_indices_intersecting_clip(
                scene,
                &cached_bounds.roots,
                ClipRect {
                    x0: 0.0,
                    y0: rows.start as f32,
                    x1: width as f32,
                    y1: rows.end as f32,
                },
            )
        })
        .collect::<Vec<_>>();

    if let Some(alpha_buffer) = alpha_buffer.as_deref_mut() {
        global_worker_pool().scope(|scope| {
            for (((worker_buffer, worker_alpha_buffer), rows), root_indices) in buffer
                .chunks_mut(pixels_per_band)
                .zip(alpha_buffer.chunks_mut(pixels_per_band))
                .zip(bands.iter().copied())
                .zip(band_root_indices.iter())
            {
                let band_clip = ClipRect {
                    x0: 0.0,
                    y0: rows.start as f32,
                    x1: width as f32,
                    y1: rows.end as f32,
                };
                scope.spawn(move || {
                    with_render_alpha_target(Some(worker_alpha_buffer), || {
                        with_render_buffer_rows(rows, || {
                            worker_buffer.fill(clear);
                            fill_current_alpha_span(0, worker_buffer.len(), clear_color.a);
                            draw_cached_root_indices(
                                scene,
                                &cached_bounds.roots,
                                root_indices,
                                worker_buffer,
                                width,
                                height,
                                band_clip,
                                clear_color,
                                glass_mode,
                            );
                        });
                    });
                });
            }
        });
    } else {
        global_worker_pool().scope(|scope| {
            for ((worker_buffer, rows), root_indices) in buffer
                .chunks_mut(pixels_per_band)
                .zip(bands.iter().copied())
                .zip(band_root_indices.iter())
            {
                let band_clip = ClipRect {
                    x0: 0.0,
                    y0: rows.start as f32,
                    x1: width as f32,
                    y1: rows.end as f32,
                };
                scope.spawn(move || {
                    with_render_buffer_rows(rows, || {
                        worker_buffer.fill(clear);
                        draw_cached_root_indices(
                            scene,
                            &cached_bounds.roots,
                            root_indices,
                            worker_buffer,
                            width,
                            height,
                            band_clip,
                            clear_color,
                            glass_mode,
                        );
                    });
                });
            }
        });
    }

    bands.len()
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn render_scene_update(
    previous_scene: &[RenderNode],
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
) {
    let _ = render_scene_update_roots(
        previous_scene,
        None,
        scene,
        buffer,
        width,
        height,
        clear_color,
        GlassRenderMode::Fallback,
    );
}

#[cfg_attr(not(test), allow(dead_code))]
fn render_scene_update_internal_from_roots(
    previous_scene: &[RenderNode],
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
) -> PaintStats {
    render_scene_update_internal_from_roots_with_glass(
        previous_scene,
        None,
        scene,
        buffer,
        width,
        height,
        clear_color,
        GlassRenderMode::Fallback,
    )
}

fn render_scene_update_internal_from_roots_with_glass(
    previous_scene: &[RenderNode],
    previous_bounds: Option<&CachedSceneBounds>,
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
) -> PaintStats {
    render_scene_update_roots(
        previous_scene,
        previous_bounds,
        scene,
        buffer,
        width,
        height,
        clear_color,
        glass_mode,
    )
}

fn render_scene_update_roots(
    previous_scene: &[RenderNode],
    previous_bounds: Option<&CachedSceneBounds>,
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
) -> PaintStats {
    let scene_diff =
        prepare_scene_diff_with_previous_bounds(previous_scene, previous_bounds, scene);
    let mut dirty_regions = scene_diff.dirty_regions;
    if dirty_regions.is_empty() {
        return PaintStats {
            scene_bounds: Some(scene_diff.current_bounds),
            ..PaintStats::default()
        };
    }
    let full_clip = ClipRect::full(width as f32, height as f32);
    let computed_previous_bounds;
    let prev_roots = match previous_bounds {
        Some(b) => &b.roots,
        None => {
            computed_previous_bounds = cache_scene_subtree_bounds(previous_scene);
            &computed_previous_bounds.roots
        }
    };
    let max_backdrop_blur_radius =
        visible_scene_max_backdrop_blur_radius(previous_scene, prev_roots, full_clip).max(
            visible_scene_max_backdrop_blur_radius(
                scene,
                &scene_diff.current_bounds.roots,
                full_clip,
            ),
        );
    if max_backdrop_blur_radius > 0.0 {
        dirty_regions.iter_mut().for_each(|region| {
            *region = region.expand(max_backdrop_blur_radius);
        });
    }

    coalesce_dirty_regions(&mut dirty_regions);
    let mut snapped_dirty_regions = dirty_regions
        .into_iter()
        .filter_map(|dirty_region| {
            dirty_region
                .intersect(full_clip)
                .and_then(|clip| snap_clip_to_pixel_grid(clip, width, height))
        })
        .collect::<Vec<_>>();
    if snapped_dirty_regions.is_empty() {
        return PaintStats {
            scene_bounds: Some(scene_diff.current_bounds),
            ..PaintStats::default()
        };
    }

    coalesce_dirty_regions(&mut snapped_dirty_regions);
    coalesce_nearby_dirty_regions(&mut snapped_dirty_regions);
    let dirty_region_count = snapped_dirty_regions.len();
    let dirty_pixels = clip_rects_pixel_count(&snapped_dirty_regions, width, height);
    let planned_dirty_jobs = build_incremental_render_jobs(&snapped_dirty_regions, width, height);
    let incremental_worker_count = if max_backdrop_blur_radius > 0.0 {
        1
    } else {
        incremental_render_worker_count(&planned_dirty_jobs)
    };
    let incremental_dirty_jobs = incremental_scene_pass_count(
        dirty_region_count,
        planned_dirty_jobs.len(),
        incremental_worker_count,
    );
    let incremental_cost_worker_count = if max_backdrop_blur_radius > 0.0 {
        1
    } else {
        incremental_render_cost_worker_count(&planned_dirty_jobs)
    };
    let incremental_fallback_scene_passes = incremental_scene_passes_for_full_redraw_heuristic(
        dirty_region_count,
        planned_dirty_jobs.len(),
        incremental_cost_worker_count,
    );
    if let Some(reason) = should_full_redraw(
        dirty_region_count,
        dirty_pixels,
        scene_diff.current_bounds.node_count,
        incremental_fallback_scene_passes,
        width,
        height,
    ) {
        let mut stats = render_to_buffer_internal_with_cached_bounds(
            scene,
            Some(&scene_diff.current_bounds),
            buffer,
            width,
            height,
            clear_color,
            glass_mode,
            None,
        );
        stats.dirty_regions = dirty_region_count;
        stats.dirty_jobs = incremental_dirty_jobs;
        stats.damage_pixels = dirty_pixels;
        stats.reason = reason;
        stats.scene_bounds = Some(scene_diff.current_bounds);
        return stats;
    }

    if max_backdrop_blur_radius <= 0.0 && incremental_worker_count > 1 {
        render_scene_update_parallel(
            scene,
            &scene_diff.current_bounds.roots,
            buffer,
            width,
            height,
            clear_color,
            &planned_dirty_jobs,
            incremental_worker_count,
            glass_mode,
        );
        return PaintStats {
            workers: incremental_worker_count,
            dirty_regions: dirty_region_count,
            dirty_jobs: incremental_dirty_jobs,
            damage_pixels: dirty_pixels,
            painted_pixels: dirty_pixels,
            scene_passes: incremental_dirty_jobs,
            mode: FramePaintMode::Incremental,
            reason: FramePaintReason::IncrementalDamage,
            damage_rects: Some(snapped_dirty_regions),
            scene_bounds: Some(scene_diff.current_bounds),
        };
    }

    let damage_rects = Some(snapped_dirty_regions.clone());
    for dirty_region in snapped_dirty_regions {
        clear_clip(buffer, width, height, dirty_region, clear_color);
        let root_indices =
            root_indices_intersecting_clip(scene, &scene_diff.current_bounds.roots, dirty_region);
        draw_cached_root_indices(
            scene,
            &scene_diff.current_bounds.roots,
            &root_indices,
            buffer,
            width,
            height,
            dirty_region,
            clear_color,
            glass_mode,
        );
    }

    PaintStats {
        workers: 1,
        dirty_regions: dirty_region_count,
        dirty_jobs: incremental_dirty_jobs,
        damage_pixels: dirty_pixels,
        painted_pixels: dirty_pixels,
        scene_passes: incremental_dirty_jobs,
        mode: FramePaintMode::Incremental,
        reason: FramePaintReason::IncrementalDamage,
        damage_rects,
        scene_bounds: Some(scene_diff.current_bounds),
    }
}

fn render_scene_update_parallel(
    scene: &[RenderNode],
    cached_bounds: &[CachedSubtreeBounds],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    dirty_jobs: &[DirtyRenderJob],
    worker_count: usize,
    glass_mode: GlassRenderMode,
) {
    let worker_count = worker_count.max(1).min(dirty_jobs.len().max(1));
    let job_rows = dirty_jobs
        .iter()
        .map(|job| {
            dirty_job_group_rows(std::slice::from_ref(job))
                .expect("dirty render jobs should contain a non-empty row span")
        })
        .collect::<Vec<_>>();
    let job_root_indices = dirty_jobs
        .iter()
        .map(|job| root_indices_intersecting_clip(scene, cached_bounds, job.clip))
        .collect::<Vec<_>>();
    let worker_buffer_len = job_rows
        .iter()
        .map(|rows| rows.pixel_len(width))
        .max()
        .unwrap_or_default();
    let clear = pack_rgba(clear_color);
    let worker_buffer_lengths = vec![worker_buffer_len; worker_count];
    let mut worker_buffers = acquire_worker_buffers(&worker_buffer_lengths);
    let next_job = AtomicUsize::new(0);
    let output = Mutex::new(buffer);

    // Each executor owns one reusable strip buffer and pulls another strip as
    // soon as it finishes. Static row grouping made the transform-heavy strip
    // at the bottom of the card the tail of otherwise-complete frames. Copying
    // the narrow completed clips under a short lock keeps scratch storage
    // bounded by worker_count * one strip rather than one buffer per job.
    global_worker_pool().scope(|scope| {
        for worker_buffer in &mut worker_buffers {
            let next_job = &next_job;
            let output = &output;
            let job_rows = &job_rows;
            let job_root_indices = &job_root_indices;
            scope.spawn(move || {
                loop {
                    let job_index = next_job.fetch_add(1, AtomicOrdering::Relaxed);
                    let Some(job) = dirty_jobs.get(job_index) else {
                        break;
                    };
                    let rows = job_rows[job_index];
                    with_render_buffer_rows(rows, || {
                        clear_clip_packed(
                            worker_buffer,
                            width,
                            height,
                            job.clip,
                            clear,
                            clear_color.a,
                        );
                        draw_cached_root_indices(
                            scene,
                            cached_bounds,
                            &job_root_indices[job_index],
                            worker_buffer,
                            width,
                            height,
                            job.clip,
                            clear_color,
                            glass_mode,
                        );
                    });

                    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(job.clip, width, height) else {
                        continue;
                    };
                    let mut output = output.lock().unwrap_or_else(|poison| poison.into_inner());
                    for y in y0..y1 {
                        let destination_row_start = y as usize * width;
                        let source_row_start = (y as usize - rows.start) * width;
                        let destination_start = destination_row_start + x0 as usize;
                        let destination_end = destination_row_start + x1 as usize;
                        let source_start = source_row_start + x0 as usize;
                        let source_end = source_row_start + x1 as usize;
                        output[destination_start..destination_end]
                            .copy_from_slice(&worker_buffer[source_start..source_end]);
                    }
                }
            });
        }
    });

    drop(output);
    release_worker_buffers(worker_buffers);
}

fn build_incremental_render_jobs(
    dirty_regions: &[ClipRect],
    width: usize,
    height: usize,
) -> Vec<DirtyRenderJob> {
    let mut jobs = Vec::new();

    for &dirty_region in dirty_regions {
        let Some((x0, y0, x1, y1)) = clip_pixel_bounds(dirty_region, width, height) else {
            continue;
        };

        let band_height = INCREMENTAL_RENDER_ROWS_PER_JOB.max(1);
        let region_width = (x1 - x0).max(0) as usize;
        for band_y0 in (y0 as usize..y1 as usize).step_by(band_height) {
            let band_y1 = (band_y0 + band_height).min(y1 as usize);
            let pixel_count = region_width.saturating_mul(band_y1.saturating_sub(band_y0));
            if pixel_count == 0 {
                continue;
            }
            jobs.push(DirtyRenderJob {
                clip: ClipRect {
                    x0: x0 as f32,
                    y0: band_y0 as f32,
                    x1: x1 as f32,
                    y1: band_y1 as f32,
                },
                pixel_count,
            });
        }
    }

    jobs
}

#[cfg(test)]
fn distribute_dirty_render_jobs(
    dirty_jobs: &[DirtyRenderJob],
    worker_count: usize,
) -> Vec<Vec<DirtyRenderJob>> {
    let worker_count = worker_count.max(1).min(dirty_jobs.len().max(1));
    let mut jobs = dirty_jobs.to_vec();
    jobs.sort_by(|left, right| {
        left.clip
            .y0
            .total_cmp(&right.clip.y0)
            .then_with(|| left.clip.x0.total_cmp(&right.clip.x0))
            .then_with(|| right.pixel_count.cmp(&left.pixel_count))
    });

    let mut groups = Vec::with_capacity(worker_count);
    let mut start = 0;
    let mut remaining_pixels = jobs.iter().map(|job| job.pixel_count).sum::<usize>();

    for group_index in 0..worker_count {
        if start >= jobs.len() {
            break;
        }
        let remaining_workers = worker_count - group_index;
        if remaining_workers == 1 {
            groups.push(jobs[start..].to_vec());
            break;
        }

        let target_load = remaining_pixels.div_ceil(remaining_workers).max(1);
        let mut end = start;
        let mut load = 0_usize;
        while end < jobs.len() {
            let next_load = load.saturating_add(jobs[end].pixel_count);
            let jobs_left_after = jobs.len().saturating_sub(end + 1);
            let workers_left_after = remaining_workers - 1;
            let enough_jobs_for_remaining = jobs_left_after >= workers_left_after;
            if end > start && next_load > target_load && enough_jobs_for_remaining {
                break;
            }
            load = next_load;
            end += 1;
            if load >= target_load && enough_jobs_for_remaining {
                break;
            }
        }
        if end == start {
            end = (start + 1).min(jobs.len());
            load = jobs[start].pixel_count;
        }
        groups.push(jobs[start..end].to_vec());
        start = end;
        remaining_pixels = remaining_pixels.saturating_sub(load);
    }

    groups
        .into_iter()
        .filter(|group| !group.is_empty())
        .collect()
}

fn incremental_render_worker_count(dirty_jobs: &[DirtyRenderJob]) -> usize {
    let available_workers = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(MAX_RENDER_WORKERS);
    incremental_render_worker_count_with_available(dirty_jobs, available_workers)
}

fn incremental_render_worker_count_with_available(
    dirty_jobs: &[DirtyRenderJob],
    available_workers: usize,
) -> usize {
    if dirty_jobs.len() <= 1 {
        return 1;
    }

    let total_dirty_pixels = dirty_jobs.iter().map(|job| job.pixel_count).sum::<usize>();
    if total_dirty_pixels < MIN_PARALLEL_INCREMENTAL_PIXELS {
        return 1;
    }

    let max_workers_from_pixels = total_dirty_pixels
        .div_ceil(TARGET_INCREMENTAL_PIXELS_PER_WORKER)
        .max(1);
    available_workers
        .max(1)
        .min(MAX_RENDER_WORKERS)
        .min(dirty_jobs.len())
        .min(max_workers_from_pixels)
        .max(1)
}

fn incremental_render_cost_worker_count(dirty_jobs: &[DirtyRenderJob]) -> usize {
    if dirty_jobs.len() <= 1 {
        return 1;
    }

    let total_dirty_pixels = dirty_jobs.iter().map(|job| job.pixel_count).sum::<usize>();
    if total_dirty_pixels < MIN_PARALLEL_INCREMENTAL_PIXELS {
        return 1;
    }

    let max_workers_from_pixels = total_dirty_pixels
        .div_ceil(INCREMENTAL_COST_PIXELS_PER_WORKER)
        .max(1);
    let max_workers_from_jobs = dirty_jobs
        .len()
        .div_ceil(INCREMENTAL_COST_JOBS_PER_WORKER)
        .max(1);
    thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(MAX_RENDER_WORKERS)
        .min(dirty_jobs.len())
        .min(max_workers_from_pixels)
        .min(max_workers_from_jobs)
        .max(1)
}

fn draw_cached_root_indices(
    scene: &[RenderNode],
    cached_bounds: &[CachedSubtreeBounds],
    root_indices: &[usize],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    clear_color: Color,
    glass_mode: GlassRenderMode,
) {
    for &root_index in root_indices {
        let Some(node) = scene.get(root_index) else {
            continue;
        };
        let Some(bounds) = cached_bounds.get(root_index) else {
            continue;
        };
        draw_node_with_cached_bounds(
            node,
            bounds,
            buffer,
            width,
            height,
            clip,
            clear_color,
            glass_mode,
        );
    }
}

fn incremental_scene_pass_count(
    dirty_region_count: usize,
    dirty_job_count: usize,
    worker_count: usize,
) -> usize {
    if worker_count > 1 {
        dirty_job_count.max(1)
    } else {
        dirty_region_count.max(1)
    }
}

fn incremental_scene_passes_for_full_redraw_heuristic(
    dirty_region_count: usize,
    dirty_job_count: usize,
    worker_count: usize,
) -> usize {
    if worker_count > 1 {
        dirty_job_count.div_ceil(worker_count.max(1)).max(1)
    } else {
        dirty_region_count.max(1)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn should_present_scene(
    previous_scene: Option<&ExtractedScene>,
    scene: &ExtractedScene,
    resized: bool,
) -> bool {
    should_present_scene_from_roots(
        previous_scene.map(|previous_scene| previous_scene.roots.as_slice()),
        &scene.roots,
        resized,
    )
}

fn should_present_scene_from_roots(
    previous_scene: Option<&[RenderNode]>,
    scene: &[RenderNode],
    resized: bool,
) -> bool {
    if resized {
        return true;
    }

    let Some(previous_scene) = previous_scene else {
        return true;
    };

    !scenes_match_visuals(previous_scene, scene)
}

#[cfg_attr(not(test), allow(dead_code))]
fn should_present_frame(
    previous_scene: Option<&ExtractedScene>,
    scene: &ExtractedScene,
    previous_indicator: Option<scrollbar::AutoScrollIndicator>,
    indicator: Option<scrollbar::AutoScrollIndicator>,
    resized: bool,
) -> bool {
    should_present_frame_from_roots(
        previous_scene.map(|previous_scene| previous_scene.roots.as_slice()),
        &scene.roots,
        previous_indicator,
        indicator,
        resized,
    )
}

fn should_present_frame_from_roots(
    previous_scene: Option<&[RenderNode]>,
    scene: &[RenderNode],
    previous_indicator: Option<scrollbar::AutoScrollIndicator>,
    indicator: Option<scrollbar::AutoScrollIndicator>,
    resized: bool,
) -> bool {
    should_present_scene_from_roots(previous_scene, scene, resized)
        || previous_indicator != indicator
}

fn redraw_auto_scroll_indicator_regions(
    previous_indicator: Option<scrollbar::AutoScrollIndicator>,
    indicator: Option<scrollbar::AutoScrollIndicator>,
    scene: &[RenderNode],
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    alpha_buffer: Option<&mut [u8]>,
) {
    if previous_indicator.is_none() && indicator.is_none() {
        return;
    }

    with_render_alpha_target(alpha_buffer, || {
        let cached_bounds = cache_scene_subtree_bounds(scene);
        let mut bounds = Vec::new();
        if let Some(previous_indicator) = previous_indicator {
            bounds.push(scrollbar::auto_scroll_indicator_bounds(previous_indicator));
        }
        if let Some(indicator) = indicator {
            let indicator_bounds = scrollbar::auto_scroll_indicator_bounds(indicator);
            if !bounds.iter().any(|existing| *existing == indicator_bounds) {
                bounds.push(indicator_bounds);
            }
        }

        let full_clip = ClipRect::full(width as f32, height as f32);
        for bounds in bounds {
            let Some(clip) = full_clip
                .intersect(layout_clip(bounds))
                .and_then(|clip| snap_clip_to_pixel_grid(clip, width, height))
            else {
                continue;
            };
            clear_clip(buffer, width, height, clip, clear_color);
            let root_indices = root_indices_intersecting_clip(scene, &cached_bounds.roots, clip);
            draw_cached_root_indices(
                scene,
                &cached_bounds.roots,
                &root_indices,
                buffer,
                width,
                height,
                clip,
                clear_color,
                glass_mode,
            );
        }

        if let Some(indicator) = indicator {
            scrollbar::draw_auto_scroll_indicator(indicator, buffer, width, height);
        }
    });
}

fn scenes_match_visuals(left: &[RenderNode], right: &[RenderNode]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(left, right)| render_nodes_match_visuals(left, right))
}

fn render_nodes_match_visuals(left: &RenderNode, right: &RenderNode) -> bool {
    render_nodes_match_own_visuals(left, right)
        && scenes_match_visuals(&left.children, &right.children)
}

fn render_nodes_match_own_visuals(left: &RenderNode, right: &RenderNode) -> bool {
    left.kind == right.kind
        && left.layout == right.layout
        && left.style == right.style
        && left.text_edit == right.text_edit
        && left.content_inset == right.content_inset
        && left.scrollbars == right.scrollbars
}

fn render_nodes_match_own_visuals_ignoring_projection(
    left: &RenderNode,
    right: &RenderNode,
) -> bool {
    left.kind == right.kind
        && left.layout == right.layout
        && left.text_edit == right.text_edit
        && left.content_inset == right.content_inset
        && left.scrollbars == right.scrollbars
        && visual_styles_match_ignoring_projection(&left.style, &right.style)
}

fn visual_styles_match_ignoring_projection(left: &VisualStyle, right: &VisualStyle) -> bool {
    left.cache_layer == right.cache_layer
        && left.mix_blend_mode == right.mix_blend_mode
        && left.isolate_blending == right.isolate_blending
        && left.background == right.background
        && left.background_layers == right.background_layers
        && left.raster_background == right.raster_background
        && left.foreground == right.foreground
        && left.svg == right.svg
        && left.text == right.text
        && left.text_stroke == right.text_stroke
        && left.text_shadows == right.text_shadows
        && left.text_highlights == right.text_highlights
        && left.filter_drop_shadows == right.filter_drop_shadows
        && left.backdrop_blur_radius == right.backdrop_blur_radius
        && left.backdrop_occlusion == right.backdrop_occlusion
        && left.native_material == right.native_material
        && left.glass_tint == right.glass_tint
        && left.corner_radius == right.corner_radius
        && left.border == right.border
        && left.shadows == right.shadows
        && left.inset_shadows == right.inset_shadows
        && left.positioned == right.positioned
        && left.z_index == right.z_index
        && left.overflow == right.overflow
        && left.scrollbar == right.scrollbar
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CachedSceneBounds {
    pub(crate) roots: Vec<CachedSubtreeBounds>,
    pub(crate) node_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CachedSubtreeBounds {
    pub(crate) own_bounds: Option<ClipRect>,
    pub(crate) bounds: Option<ClipRect>,
    pub(crate) subtree_uses_depth: bool,
    pub(crate) subtree_uses_backdrop_blur: bool,
    pub(crate) subtree_uses_backdrop_occlusion: bool,
    pub(crate) subtree_uses_native_glass: bool,
    pub(crate) subtree_uses_mix_blend: bool,
    pub(crate) children: Vec<CachedSubtreeBounds>,
}

fn root_indices_intersecting_clip(
    scene: &[RenderNode],
    cached_bounds: &[CachedSubtreeBounds],
    clip: ClipRect,
) -> Vec<usize> {
    let mut indices = cached_bounds
        .iter()
        .enumerate()
        .filter_map(|(index, bounds)| {
            bounds
                .bounds
                .and_then(|node_bounds| clip.intersect(node_bounds))
                .map(|_| index)
        })
        .collect::<Vec<_>>();
    sort_indices_by_stacking(scene, &mut indices);
    indices
}

fn sorted_scene_indices(scene: &[RenderNode]) -> Vec<usize> {
    let mut indices = (0..scene.len()).collect::<Vec<_>>();
    sort_indices_by_stacking(scene, &mut indices);
    indices
}

fn sort_indices_by_stacking(nodes: &[RenderNode], indices: &mut [usize]) {
    indices.sort_by(|left, right| {
        let left_level = nodes
            .get(*left)
            .map(stacking_context_level)
            .unwrap_or_default();
        let right_level = nodes
            .get(*right)
            .map(stacking_context_level)
            .unwrap_or_default();
        left_level.cmp(&right_level).then(left.cmp(right))
    });
}

#[derive(Clone, Copy, Debug)]
struct ProjectedChildEntry {
    index: usize,
    depth: f32,
    stacking_level: i32,
}

fn node_requires_projected_path(node: &RenderNode) -> bool {
    !node.style.transform.is_identity()
        || node.style.perspective.is_some()
        || node.style.transform_style == TransformStyleMode::Preserve3d
}

fn node_child_perspective(node: &RenderNode) -> Option<PerspectiveContext> {
    perspective_context(node.layout, node.style.perspective)
}

fn active_child_perspective(
    node: &RenderNode,
    inherited_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
) -> Option<PerspectiveContext> {
    node_child_perspective(node).or(
        (node.style.transform_style == TransformStyleMode::Preserve3d || in_3d_context)
            .then_some(inherited_perspective)
            .flatten(),
    )
}

fn node_sorts_projected_children(node: &RenderNode, in_3d_context: bool) -> bool {
    node.style.perspective.is_some()
        || node.style.transform_style == TransformStyleMode::Preserve3d
        || in_3d_context
}

fn sort_projected_children(entries: &mut [ProjectedChildEntry], sort_by_depth: bool) {
    if sort_by_depth {
        entries.sort_by(|left, right| {
            left.depth
                .partial_cmp(&right.depth)
                .unwrap_or(Ordering::Equal)
                .then(left.index.cmp(&right.index))
        });
    } else {
        entries.sort_by(|left, right| {
            left.stacking_level
                .cmp(&right.stacking_level)
                .then(left.index.cmp(&right.index))
        });
    }
}

fn projected_children(
    node: &RenderNode,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    sort_by_depth: bool,
) -> Vec<ProjectedChildEntry> {
    let mut entries = node
        .children
        .iter()
        .enumerate()
        .filter_map(|(index, child)| {
            let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
                child.layout,
                &child.style.transform,
            ));
            let center_x = child.layout.x + child.layout.width * 0.5;
            let center_y = child.layout.y + child.layout.height * 0.5;
            Some(ProjectedChildEntry {
                index,
                depth: project_world_point(
                    world_matrix,
                    parent_perspective,
                    center_x,
                    center_y,
                    0.0,
                )
                .map(|(_, _, z)| z)
                .unwrap_or(f32::NEG_INFINITY),
                stacking_level: stacking_context_level(child),
            })
        })
        .collect::<Vec<_>>();
    sort_projected_children(&mut entries, sort_by_depth);
    entries
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ClipRect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl ClipRect {
    fn full(width: f32, height: f32) -> Self {
        Self {
            x0: 0.0,
            y0: 0.0,
            x1: width,
            y1: height,
        }
    }

    fn unbounded() -> Self {
        Self {
            x0: f32::MIN,
            y0: f32::MIN,
            x1: f32::MAX,
            y1: f32::MAX,
        }
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let clipped = Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        };

        (!clipped.is_empty()).then_some(clipped)
    }

    fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x0 && y >= self.y0 && x < self.x1 && y < self.y1
    }

    fn contains_rect(self, other: Self) -> bool {
        self.x0 <= other.x0 && self.y0 <= other.y0 && self.x1 >= other.x1 && self.y1 >= other.y1
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn expand(self, amount: f32) -> Self {
        let amount = amount.max(0.0);
        Self {
            x0: self.x0 - amount,
            y0: self.y0 - amount,
            x1: self.x1 + amount,
            y1: self.y1 + amount,
        }
    }

    fn overlaps_or_touches(self, other: Self) -> bool {
        self.x0 <= other.x1 && self.x1 >= other.x0 && self.y0 <= other.y1 && self.y1 >= other.y0
    }

    fn area(self) -> f32 {
        if self.is_empty() {
            0.0
        } else {
            (self.x1 - self.x0) * (self.y1 - self.y0)
        }
    }

    fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn width(self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    fn height(self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
}

fn child_3d_context(node: &RenderNode, in_3d_context: bool) -> bool {
    in_3d_context
        || node.style.perspective.is_some()
        || node.style.transform_style == TransformStyleMode::Preserve3d
}

fn node_has_rounded_overflow_clip(node: &RenderNode) -> bool {
    node.style.overflow.clips_any_axis()
        && !corner_radius_is_zero(node.layout, node.style.corner_radius)
}

#[derive(Clone)]
enum DeferredRenderClip {
    Rect(ClipRect),
    State(ClipState),
}

struct DeferredRenderStackingContext<'a> {
    node: &'a RenderNode,
    cached_bounds: &'a CachedSubtreeBounds,
    clip: DeferredRenderClip,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    level: i32,
    order: u64,
}

struct DeferredTransformedRenderStackingContext<'a> {
    node: &'a RenderNode,
    cached_bounds: &'a CachedSubtreeBounds,
    clip_state: ClipState,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    level: i32,
    order: u64,
}

fn draw_node_with_cached_bounds(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    clear_color: Color,
    glass_mode: GlassRenderMode,
) {
    draw_node_with_cached_bounds_internal(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        clip,
        clear_color,
        glass_mode,
        true,
    );
}

fn draw_node_with_cached_bounds_internal(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    if clip.is_empty()
        || cached_bounds
            .bounds
            .and_then(|bounds| clip.intersect(bounds))
            .is_none()
    {
        return;
    }

    draw_node_contents_internal(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        clip,
        None,
        false,
        clear_color,
        glass_mode,
        allow_surface_promotion,
    );
}

#[allow(dead_code)]
fn draw_node_contents(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    clear_color: Color,
) {
    draw_node_contents_internal(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        clip,
        parent_perspective,
        in_3d_context,
        clear_color,
        GlassRenderMode::Fallback,
        true,
    );
}

fn collect_deferred_render_stacking_contexts<'a>(
    node: &'a RenderNode,
    cached_bounds: &'a CachedSubtreeBounds,
    child_clip: DeferredRenderClip,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    order: &mut u64,
    deferred: &mut Vec<DeferredRenderStackingContext<'a>>,
) {
    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    for (index, child) in node.children.iter().enumerate() {
        let Some(child_bounds) = cached_bounds.children.get(index) else {
            continue;
        };
        if establishes_stacking_context(child) {
            deferred.push(DeferredRenderStackingContext {
                node: child,
                cached_bounds: child_bounds,
                clip: child_clip.clone(),
                parent_perspective: child_perspective,
                in_3d_context: child_context,
                level: stacking_context_level(child),
                order: *order,
            });
            *order = order.wrapping_add(1);
        } else if !node_requires_projected_path(child)
            && let Some(descendant_clip) = descendant_render_clip(&child_clip, child)
        {
            collect_deferred_render_stacking_contexts(
                child,
                child_bounds,
                descendant_clip,
                child_perspective,
                child_context,
                order,
                deferred,
            );
        }
    }
}

fn descendant_render_clip(
    parent_child_clip: &DeferredRenderClip,
    node: &RenderNode,
) -> Option<DeferredRenderClip> {
    if !node.style.overflow.clips_any_axis() {
        return Some(parent_child_clip.clone());
    }

    match parent_child_clip {
        DeferredRenderClip::Rect(clip) => {
            if node_has_rounded_overflow_clip(node) {
                ClipState::new(*clip)
                    .push_layout_clip(
                        node.layout,
                        node.style.corner_radius,
                        AffineTransform::IDENTITY,
                    )
                    .map(DeferredRenderClip::State)
            } else {
                clip.intersect(layout_clip(node.layout))
                    .map(DeferredRenderClip::Rect)
            }
        }
        DeferredRenderClip::State(clip_state) => clip_state
            .push_layout_clip(
                node.layout,
                node.style.corner_radius,
                AffineTransform::IDENTITY,
            )
            .map(DeferredRenderClip::State),
    }
}

fn sort_deferred_render_contexts(entries: &mut [DeferredRenderStackingContext<'_>]) {
    entries.sort_by(|left, right| {
        left.level
            .cmp(&right.level)
            .then(left.order.cmp(&right.order))
    });
}

fn draw_deferred_render_context(
    entry: &DeferredRenderStackingContext<'_>,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    match &entry.clip {
        DeferredRenderClip::Rect(clip) if !node_requires_projected_path(entry.node) => {
            draw_node_contents_internal(
                entry.node,
                entry.cached_bounds,
                buffer,
                width,
                height,
                *clip,
                entry.parent_perspective,
                entry.in_3d_context,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        }
        DeferredRenderClip::Rect(clip) => draw_node_transformed_internal(
            entry.node,
            entry.cached_bounds,
            buffer,
            width,
            height,
            TransformMatrix3d::IDENTITY,
            entry.parent_perspective,
            &ClipState::new(*clip),
            entry.in_3d_context,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        ),
        DeferredRenderClip::State(clip_state) => draw_node_transformed_internal(
            entry.node,
            entry.cached_bounds,
            buffer,
            width,
            height,
            TransformMatrix3d::IDENTITY,
            entry.parent_perspective,
            clip_state,
            entry.in_3d_context,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        ),
    }
}

fn collect_deferred_transformed_render_stacking_contexts<'a>(
    node: &'a RenderNode,
    cached_bounds: &'a CachedSubtreeBounds,
    child_clip_state: &ClipState,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    order: &mut u64,
    deferred: &mut Vec<DeferredTransformedRenderStackingContext<'a>>,
) {
    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    for (index, child) in node.children.iter().enumerate() {
        let Some(child_bounds) = cached_bounds.children.get(index) else {
            continue;
        };
        if establishes_stacking_context(child) {
            deferred.push(DeferredTransformedRenderStackingContext {
                node: child,
                cached_bounds: child_bounds,
                clip_state: child_clip_state.clone(),
                parent_world_matrix,
                parent_perspective: child_perspective,
                in_3d_context: child_context,
                level: stacking_context_level(child),
                order: *order,
            });
            *order = order.wrapping_add(1);
        } else if !node_requires_projected_path(child)
            && let Some(descendant_clip_state) = descendant_transformed_render_clip(
                child_clip_state,
                parent_world_matrix,
                child_perspective,
                child,
            )
        {
            collect_deferred_transformed_render_stacking_contexts(
                child,
                child_bounds,
                &descendant_clip_state,
                parent_world_matrix,
                child_perspective,
                child_context,
                order,
                deferred,
            );
        }
    }
}

fn descendant_transformed_render_clip(
    parent_child_clip_state: &ClipState,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    node: &RenderNode,
) -> Option<ClipState> {
    if !node.style.overflow.clips_any_axis() {
        return Some(parent_child_clip_state.clone());
    }

    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let matrix = project_world_transform_matrix(node.layout, world_matrix, parent_perspective)?;
    parent_child_clip_state.push_layout_clip(node.layout, node.style.corner_radius, matrix)
}

fn sort_deferred_transformed_render_contexts(
    entries: &mut [DeferredTransformedRenderStackingContext<'_>],
) {
    entries.sort_by(|left, right| {
        left.level
            .cmp(&right.level)
            .then(left.order.cmp(&right.order))
    });
}

fn draw_deferred_transformed_render_context(
    entry: &DeferredTransformedRenderStackingContext<'_>,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    draw_node_transformed_internal(
        entry.node,
        entry.cached_bounds,
        buffer,
        width,
        height,
        entry.parent_world_matrix,
        entry.parent_perspective,
        &entry.clip_state,
        entry.in_3d_context,
        clear_color,
        glass_mode,
        allow_surface_promotion,
    );
}

fn draw_node_contents_internal(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    draw_node_contents_internal_impl(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        clip,
        parent_perspective,
        in_3d_context,
        clear_color,
        glass_mode,
        allow_surface_promotion,
        true,
        false,
    );
}

fn draw_node_contents_in_current_stacking_context(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    draw_node_contents_internal_impl(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        clip,
        parent_perspective,
        in_3d_context,
        clear_color,
        glass_mode,
        allow_surface_promotion,
        false,
        false,
    );
}

fn draw_node_contents_internal_impl(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
    draw_deferred_stacking_contexts: bool,
    drawing_blend_group: bool,
) {
    if clip.is_empty()
        || cached_bounds
            .bounds
            .and_then(|bounds| bounds.intersect(clip))
            .is_none()
    {
        return;
    }

    if allow_surface_promotion
        && node.style.cache_layer
        && !node_requires_projected_path(node)
        && !in_3d_context
        && parent_perspective.is_none()
        && node_can_use_promoted_surface(node, cached_bounds)
        && let Some(surface) = cached_promoted_surface(node, width, height)
    {
        draw_cached_surface_transformed(
            buffer,
            width,
            height,
            surface.as_ref(),
            AffineTransform::IDENTITY,
            &ClipState::new(clip),
        );
        return;
    }

    if node_requires_projected_path(node) {
        draw_node_transformed_internal(
            node,
            cached_bounds,
            buffer,
            width,
            height,
            TransformMatrix3d::IDENTITY,
            parent_perspective,
            &ClipState::new(clip),
            in_3d_context,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        );
        return;
    }

    if !drawing_blend_group
        && blend::needs_group(node, cached_bounds)
        && let Some(bounds) = cached_bounds
            .bounds
            .and_then(|bounds| bounds.intersect(clip))
    {
        blend::draw_group(
            node.style.mix_blend_mode,
            buffer,
            width,
            height,
            bounds,
            |buffer| {
                draw_node_contents_internal_impl(
                    node,
                    cached_bounds,
                    buffer,
                    width,
                    height,
                    clip,
                    parent_perspective,
                    in_3d_context,
                    clear_color,
                    glass_mode,
                    false,
                    draw_deferred_stacking_contexts,
                    true,
                );
            },
        );
        return;
    }

    draw_backdrop_occlusion(node, buffer, width, height, clip, clear_color);

    draw_glass_surface(node, buffer, width, height, clip, glass_mode);

    backdrop::draw_backdrop_blur(
        buffer,
        width,
        height,
        node.layout,
        node.style.corner_radius,
        node.style.backdrop_blur_radius,
        clip,
    );

    for shadow in &node.style.shadows {
        draw_shadow(
            buffer,
            width,
            height,
            node.layout,
            node.style.corner_radius,
            *shadow,
            clip,
        );
    }

    if !matches!(node.kind, RenderKind::Text(_)) {
        for shadow in &node.style.filter_drop_shadows {
            draw_shadow_effect(
                buffer,
                width,
                height,
                node.layout,
                node.style.corner_radius,
                *shadow,
                node.style.foreground,
                clip,
            );
        }
    }

    draw_background_and_border(node, buffer, width, height, clip);

    for shadow in &node.style.inset_shadows {
        draw_inset_shadow(
            buffer,
            width,
            height,
            node.layout,
            node.style.corner_radius,
            *shadow,
            clip,
        );
    }

    if let RenderKind::Text(content) = &node.kind {
        let text_layout = scrollbar::text_layout(node);
        let text_clip = scrollbar::text_clip(node, clip);
        if node
            .text_edit
            .as_ref()
            .is_none_or(|edit| edit.selection.is_none())
        {
            fonts::draw_text(
                buffer,
                width,
                height,
                text_layout,
                content,
                node.text_layout.as_ref(),
                &node.style,
                text_clip,
            );
        }
        draw_text_edit_decorations(
            buffer,
            width,
            height,
            text_layout,
            content,
            node.text_layout.as_ref(),
            &node.style,
            node.text_edit.as_ref(),
            text_clip,
        );
    } else if let RenderKind::Svg(scene) = &node.kind {
        svg::draw_svg_scene(buffer, width, height, node.layout, scene, clip);
    } else {
        draw_empty_text_edit_decorations(
            buffer,
            width,
            height,
            scrollbar::text_layout(node),
            &node.style,
            node.text_edit.as_ref(),
            clip,
        );
    }

    if node_has_rounded_overflow_clip(node) {
        let Some(child_clip_state) = ClipState::new(clip).push_layout_clip(
            node.layout,
            node.style.corner_radius,
            AffineTransform::IDENTITY,
        ) else {
            return;
        };
        let child_context = child_3d_context(node, in_3d_context);
        let child_perspective = active_child_perspective(node, parent_perspective, child_context);
        let mut deferred = Vec::new();
        if draw_deferred_stacking_contexts {
            let mut order = 0;
            collect_deferred_render_stacking_contexts(
                node,
                cached_bounds,
                DeferredRenderClip::State(child_clip_state.clone()),
                parent_perspective,
                in_3d_context,
                &mut order,
                &mut deferred,
            );
            sort_deferred_render_contexts(&mut deferred);
        }

        for entry in deferred.iter().filter(|entry| entry.level < 0) {
            draw_deferred_render_context(
                entry,
                buffer,
                width,
                height,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        }

        for (index, child) in node.children.iter().enumerate() {
            if establishes_stacking_context(child) {
                continue;
            }
            let child_bounds = &cached_bounds.children[index];
            if !node_requires_projected_path(child) {
                draw_node_transformed_in_current_stacking_context(
                    child,
                    child_bounds,
                    buffer,
                    width,
                    height,
                    TransformMatrix3d::IDENTITY,
                    child_perspective,
                    &child_clip_state,
                    child_context,
                    clear_color,
                    glass_mode,
                    allow_surface_promotion,
                );
            } else {
                draw_node_transformed_internal(
                    child,
                    child_bounds,
                    buffer,
                    width,
                    height,
                    TransformMatrix3d::IDENTITY,
                    child_perspective,
                    &child_clip_state,
                    child_context,
                    clear_color,
                    glass_mode,
                    allow_surface_promotion,
                );
            }
        }

        scrollbar::draw_scrollbars(node, buffer, width, height, clip);
        for entry in deferred.iter().filter(|entry| entry.level >= 0) {
            draw_deferred_render_context(
                entry,
                buffer,
                width,
                height,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        }
        return;
    }

    let child_clip = if node.style.overflow.clips_any_axis() {
        clip.intersect(layout_clip(node.layout))
    } else {
        Some(clip)
    };

    let Some(child_clip) = child_clip else {
        return;
    };

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let mut deferred = Vec::new();
    if draw_deferred_stacking_contexts {
        let mut order = 0;
        collect_deferred_render_stacking_contexts(
            node,
            cached_bounds,
            DeferredRenderClip::Rect(child_clip),
            parent_perspective,
            in_3d_context,
            &mut order,
            &mut deferred,
        );
        sort_deferred_render_contexts(&mut deferred);
    }

    for entry in deferred.iter().filter(|entry| entry.level < 0) {
        draw_deferred_render_context(
            entry,
            buffer,
            width,
            height,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        );
    }

    for (index, child) in node.children.iter().enumerate() {
        if establishes_stacking_context(child) {
            continue;
        }
        let child_bounds = &cached_bounds.children[index];
        if !node_requires_projected_path(child) {
            draw_node_contents_in_current_stacking_context(
                child,
                child_bounds,
                buffer,
                width,
                height,
                child_clip,
                child_perspective,
                child_context,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        } else {
            draw_node_transformed_internal(
                child,
                child_bounds,
                buffer,
                width,
                height,
                TransformMatrix3d::IDENTITY,
                child_perspective,
                &ClipState::new(child_clip),
                child_context,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        }
    }

    scrollbar::draw_scrollbars(node, buffer, width, height, clip);
    for entry in deferred.iter().filter(|entry| entry.level >= 0) {
        draw_deferred_render_context(
            entry,
            buffer,
            width,
            height,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseEventKind {
    Click,
    ContextMenu,
    DblClick,
    MouseDown,
    MouseEnter,
    MouseLeave,
    MouseMove,
    MouseOut,
    MouseOver,
    MouseUp,
}

/// Dispatch a primary click through the normal scene hit testing.
/// Useful for embedded hosts and headless input tests; returns whether a handler ran.
pub fn dispatch_click(scene: &[RenderNode], x: f32, y: f32) -> bool {
    dispatch_mouse_event(scene, x, y, MouseEventKind::Click)
}

fn dispatch_mouse_event(scene: &[RenderNode], x: f32, y: f32, event: MouseEventKind) -> bool {
    let Some(handler) = hit_test_scene_for_event(scene, x, y, event) else {
        return false;
    };

    handler();
    true
}

fn dispatch_mouse_event_at_path(
    scene: &[RenderNode],
    path: &ElementPath,
    event: MouseEventKind,
) -> bool {
    let Some(handler) = find_handler_for_path(scene, path, event) else {
        return false;
    };

    handler();
    true
}

fn dispatch_hover_transition_events(
    scene: &[RenderNode],
    previous_hovered: Option<&ElementPath>,
    hovered: Option<&ElementPath>,
) -> bool {
    if previous_hovered == hovered {
        return false;
    }

    let previous_chain = previous_hovered.map(element_path_chain).unwrap_or_default();
    let hovered_chain = hovered.map(element_path_chain).unwrap_or_default();
    let shared_prefix_len = shared_path_prefix_len(&previous_chain, &hovered_chain);
    let mut triggered = false;

    if let Some(previous_hovered) = previous_hovered {
        triggered |=
            dispatch_mouse_event_at_path(scene, previous_hovered, MouseEventKind::MouseOut);
    }
    for path in previous_chain[shared_prefix_len..].iter().rev() {
        triggered |= dispatch_mouse_event_at_path(scene, path, MouseEventKind::MouseLeave);
    }

    if let Some(hovered) = hovered {
        triggered |= dispatch_mouse_event_at_path(scene, hovered, MouseEventKind::MouseOver);
    }
    for path in &hovered_chain[shared_prefix_len..] {
        triggered |= dispatch_mouse_event_at_path(scene, path, MouseEventKind::MouseEnter);
    }

    triggered
}

fn hit_test_scene_for_event(
    scene: &[RenderNode],
    x: f32,
    y: f32,
    event: MouseEventKind,
) -> Option<&(dyn Fn() + Send + Sync)> {
    sorted_scene_indices(scene)
        .into_iter()
        .rev()
        .find_map(|index| {
            let node = &scene[index];
            if !node_requires_projected_path(node) {
                hit_test_node_for_event(node, x, y, ClipRect::unbounded(), None, false, event)
            } else {
                hit_test_node_for_event_transformed(
                    node,
                    x,
                    y,
                    &ClipState::new(ClipRect::unbounded()),
                    TransformMatrix3d::IDENTITY,
                    None,
                    false,
                    event,
                )
            }
        })
}

pub fn hit_test_element_path(scene: &[RenderNode], x: f32, y: f32) -> Option<ElementPath> {
    sorted_scene_indices(scene)
        .into_iter()
        .rev()
        .find_map(|root_index| {
            let node = &scene[root_index];
            let root_path = ElementPath::root(root_index);
            if !node_requires_projected_path(node) {
                hit_test_element_path_node(
                    node,
                    x,
                    y,
                    ClipRect::unbounded(),
                    None,
                    false,
                    &root_path,
                )
            } else {
                hit_test_element_path_node_transformed(
                    node,
                    x,
                    y,
                    &ClipState::new(ClipRect::unbounded()),
                    TransformMatrix3d::IDENTITY,
                    None,
                    false,
                    &root_path,
                )
            }
        })
}

fn hit_test_node_for_event(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    event: MouseEventKind,
) -> Option<&(dyn Fn() + Send + Sync)> {
    hit_test_node_for_event_internal(
        node,
        x,
        y,
        clip,
        parent_perspective,
        in_3d_context,
        event,
        true,
    )
}

fn hit_test_node_for_event_in_current_stacking_context(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    event: MouseEventKind,
) -> Option<&(dyn Fn() + Send + Sync)> {
    hit_test_node_for_event_internal(
        node,
        x,
        y,
        clip,
        parent_perspective,
        in_3d_context,
        event,
        false,
    )
}

fn hit_test_node_for_event_internal(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    event: MouseEventKind,
    collect_deferred_stacking_contexts: bool,
) -> Option<&(dyn Fn() + Send + Sync)> {
    if !clip.contains(x, y) {
        return None;
    }
    let contains = layout_contains(node.layout, x, y);
    if !contains && node.style.overflow.clips_any_axis() {
        return None;
    }

    let child_clip = if node.style.overflow.clips_any_axis() {
        clip.intersect(layout_clip(node.layout))?
    } else {
        clip
    };

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let mut deferred = Vec::new();
    if collect_deferred_stacking_contexts {
        let mut order = 0;
        let mut traversal_path = ElementPath {
            root: usize::MAX,
            children: Vec::new(),
        };
        collect_deferred_hit_stacking_contexts(
            node,
            &mut traversal_path,
            child_clip,
            parent_perspective,
            in_3d_context,
            &mut order,
            &mut deferred,
        );
        sort_deferred_hit_contexts(&mut deferred);
    }

    for entry in deferred.iter().rev().filter(|entry| entry.level >= 0) {
        if let Some(handler) = hit_deferred_context_for_event(entry, x, y, event) {
            return Some(handler);
        }
    }

    for child in node.children.iter().rev() {
        if establishes_stacking_context(child) {
            continue;
        }
        let hit = if !node_requires_projected_path(child) {
            hit_test_node_for_event_in_current_stacking_context(
                child,
                x,
                y,
                child_clip,
                child_perspective,
                child_context,
                event,
            )
        } else {
            hit_test_node_for_event_transformed(
                child,
                x,
                y,
                &ClipState::new(child_clip),
                TransformMatrix3d::IDENTITY,
                child_perspective,
                child_context,
                event,
            )
        };
        if let Some(handler) = hit {
            return Some(handler);
        }
    }

    for entry in deferred.iter().rev().filter(|entry| entry.level < 0) {
        if let Some(handler) = hit_deferred_context_for_event(entry, x, y, event) {
            return Some(handler);
        }
    }

    contains.then(|| event_handler(node, event)).flatten()
}

fn find_handler_for_path<'a>(
    scene: &'a [RenderNode],
    path: &ElementPath,
    event: MouseEventKind,
) -> Option<&'a (dyn Fn() + Send + Sync)> {
    scene
        .iter()
        .find_map(|node| find_handler_for_path_node(node, path, event))
}

fn find_handler_for_path_node<'a>(
    node: &'a RenderNode,
    path: &ElementPath,
    event: MouseEventKind,
) -> Option<&'a (dyn Fn() + Send + Sync)> {
    if node.element_path.as_ref() == Some(path)
        && let Some(handler) = event_handler(node, event)
    {
        return Some(handler);
    }

    node.children
        .iter()
        .find_map(|child| find_handler_for_path_node(child, path, event))
}

fn event_handler(node: &RenderNode, event: MouseEventKind) -> Option<&(dyn Fn() + Send + Sync)> {
    match event {
        MouseEventKind::Click => node.handlers.click(),
        MouseEventKind::ContextMenu => node.handlers.contextmenu(),
        MouseEventKind::DblClick => node.handlers.dblclick(),
        MouseEventKind::MouseDown => node.handlers.mousedown(),
        MouseEventKind::MouseEnter => node.handlers.mouseenter(),
        MouseEventKind::MouseLeave => node.handlers.mouseleave(),
        MouseEventKind::MouseMove => node.handlers.mousemove(),
        MouseEventKind::MouseOut => node.handlers.mouseout(),
        MouseEventKind::MouseOver => node.handlers.mouseover(),
        MouseEventKind::MouseUp => node.handlers.mouseup(),
    }
}

fn element_path_chain(path: &ElementPath) -> Vec<ElementPath> {
    let mut chain = Vec::with_capacity(path.children.len() + 1);
    let mut current = ElementPath::root(path.root);
    chain.push(current.clone());

    for &child_index in &path.children {
        current = current.with_child(child_index);
        chain.push(current.clone());
    }

    chain
}

fn shared_path_prefix_len(left: &[ElementPath], right: &[ElementPath]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

struct DeferredHitStackingContext<'a> {
    node: &'a RenderNode,
    path: ElementPath,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    level: i32,
    order: u64,
}

#[cfg(test)]
thread_local! {
    static DEFERRED_HIT_COLLECTION_VISITS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

#[cfg(test)]
fn reset_deferred_hit_collection_visits() {
    DEFERRED_HIT_COLLECTION_VISITS.with(|visits| visits.set(0));
}

#[cfg(test)]
fn deferred_hit_collection_visits() -> usize {
    DEFERRED_HIT_COLLECTION_VISITS.with(std::cell::Cell::get)
}

fn collect_deferred_hit_stacking_contexts<'a>(
    node: &'a RenderNode,
    path: &mut ElementPath,
    child_clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    order: &mut u64,
    deferred: &mut Vec<DeferredHitStackingContext<'a>>,
) {
    #[cfg(test)]
    DEFERRED_HIT_COLLECTION_VISITS.with(|visits| visits.set(visits.get() + 1));

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    for (index, child) in node.children.iter().enumerate() {
        path.children.push(index);
        if establishes_stacking_context(child) {
            deferred.push(DeferredHitStackingContext {
                node: child,
                path: path.clone(),
                clip: child_clip,
                parent_perspective: child_perspective,
                in_3d_context: child_context,
                level: stacking_context_level(child),
                order: *order,
            });
            *order = order.wrapping_add(1);
        } else if !node_requires_projected_path(child) {
            let descendant_clip = if child.style.overflow.clips_any_axis() {
                child_clip.intersect(layout_clip(child.layout))
            } else {
                Some(child_clip)
            };
            if let Some(descendant_clip) = descendant_clip {
                collect_deferred_hit_stacking_contexts(
                    child,
                    path,
                    descendant_clip,
                    child_perspective,
                    child_context,
                    order,
                    deferred,
                );
            }
        }
        path.children.pop();
    }
}

fn sort_deferred_hit_contexts(entries: &mut [DeferredHitStackingContext<'_>]) {
    entries.sort_by(|left, right| {
        left.level
            .cmp(&right.level)
            .then(left.order.cmp(&right.order))
    });
}

fn hit_deferred_context_for_event<'a>(
    entry: &DeferredHitStackingContext<'a>,
    x: f32,
    y: f32,
    event: MouseEventKind,
) -> Option<&'a (dyn Fn() + Send + Sync)> {
    if !node_requires_projected_path(entry.node) {
        hit_test_node_for_event(
            entry.node,
            x,
            y,
            entry.clip,
            entry.parent_perspective,
            entry.in_3d_context,
            event,
        )
    } else {
        hit_test_node_for_event_transformed(
            entry.node,
            x,
            y,
            &ClipState::new(entry.clip),
            TransformMatrix3d::IDENTITY,
            entry.parent_perspective,
            entry.in_3d_context,
            event,
        )
    }
}

fn hit_deferred_context_element_path(
    entry: &DeferredHitStackingContext<'_>,
    x: f32,
    y: f32,
) -> Option<ElementPath> {
    if !node_requires_projected_path(entry.node) {
        hit_test_element_path_node(
            entry.node,
            x,
            y,
            entry.clip,
            entry.parent_perspective,
            entry.in_3d_context,
            &entry.path,
        )
    } else {
        hit_test_element_path_node_transformed(
            entry.node,
            x,
            y,
            &ClipState::new(entry.clip),
            TransformMatrix3d::IDENTITY,
            entry.parent_perspective,
            entry.in_3d_context,
            &entry.path,
        )
    }
}

fn hit_test_element_path_node(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    path: &ElementPath,
) -> Option<ElementPath> {
    hit_test_element_path_node_internal(
        node,
        x,
        y,
        clip,
        parent_perspective,
        in_3d_context,
        path,
        true,
    )
}

fn hit_test_element_path_node_in_current_stacking_context(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    path: &ElementPath,
) -> Option<ElementPath> {
    hit_test_element_path_node_internal(
        node,
        x,
        y,
        clip,
        parent_perspective,
        in_3d_context,
        path,
        false,
    )
}

fn hit_test_element_path_node_internal(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip: ClipRect,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    path: &ElementPath,
    collect_deferred_stacking_contexts: bool,
) -> Option<ElementPath> {
    if !clip.contains(x, y) {
        return None;
    }
    let contains = layout_contains(node.layout, x, y);
    if !contains && node.style.overflow.clips_any_axis() {
        return None;
    }

    let child_clip = if node.style.overflow.clips_any_axis() {
        clip.intersect(layout_clip(node.layout))?
    } else {
        clip
    };

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let mut deferred = Vec::new();
    if collect_deferred_stacking_contexts {
        let mut order = 0;
        let mut traversal_path = path.clone();
        collect_deferred_hit_stacking_contexts(
            node,
            &mut traversal_path,
            child_clip,
            parent_perspective,
            in_3d_context,
            &mut order,
            &mut deferred,
        );
        sort_deferred_hit_contexts(&mut deferred);
    }

    for entry in deferred.iter().rev().filter(|entry| entry.level >= 0) {
        if let Some(hit) = hit_deferred_context_element_path(entry, x, y) {
            return Some(hit);
        }
    }

    for (index, child) in node.children.iter().enumerate().rev() {
        if establishes_stacking_context(child) {
            continue;
        }
        let child_path = path.with_child(index);
        let hit = if !node_requires_projected_path(child) {
            hit_test_element_path_node_in_current_stacking_context(
                child,
                x,
                y,
                child_clip,
                child_perspective,
                child_context,
                &child_path,
            )
        } else {
            hit_test_element_path_node_transformed(
                child,
                x,
                y,
                &ClipState::new(child_clip),
                TransformMatrix3d::IDENTITY,
                child_perspective,
                child_context,
                &child_path,
            )
        };
        if let Some(hit) = hit {
            return Some(hit);
        }
    }

    for entry in deferred.iter().rev().filter(|entry| entry.level < 0) {
        if let Some(hit) = hit_deferred_context_element_path(entry, x, y) {
            return Some(hit);
        }
    }

    contains.then(|| node.element_path.clone().or_else(|| Some(path.clone())))?
}

fn hit_test_node_for_event_transformed<'a>(
    node: &'a RenderNode,
    x: f32,
    y: f32,
    clip_state: &ClipState,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    event: MouseEventKind,
) -> Option<&'a (dyn Fn() + Send + Sync)> {
    if !clip_state.contains(x, y) {
        return None;
    }

    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let matrix = project_world_transform_matrix(node.layout, world_matrix, parent_perspective)?;
    let inverse = matrix.invert()?;
    let (local_x, local_y) = inverse.transform_point(x, y);
    let contains = layout_contains(node.layout, local_x, local_y);
    if !contains && node.style.overflow.clips_any_axis() {
        return None;
    }

    let child_clip_state = if node.style.overflow.clips_any_axis() {
        clip_state.push_layout_clip(node.layout, node.style.corner_radius, matrix)?
    } else {
        clip_state.clone()
    };

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let children = projected_children(
        node,
        world_matrix,
        child_perspective,
        node_sorts_projected_children(node, child_context),
    );
    for entry in children.iter().rev() {
        let child = &node.children[entry.index];
        if let Some(handler) = hit_test_node_for_event_transformed(
            child,
            x,
            y,
            &child_clip_state,
            world_matrix,
            child_perspective,
            child_context,
            event,
        ) {
            return Some(handler);
        }
    }

    contains.then(|| event_handler(node, event)).flatten()
}

fn hit_test_element_path_node_transformed(
    node: &RenderNode,
    x: f32,
    y: f32,
    clip_state: &ClipState,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    path: &ElementPath,
) -> Option<ElementPath> {
    if !clip_state.contains(x, y) {
        return None;
    }

    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let matrix = project_world_transform_matrix(node.layout, world_matrix, parent_perspective)?;
    let inverse = matrix.invert()?;
    let (local_x, local_y) = inverse.transform_point(x, y);
    let contains = layout_contains(node.layout, local_x, local_y);
    if !contains && node.style.overflow.clips_any_axis() {
        return None;
    }

    let child_clip_state = if node.style.overflow.clips_any_axis() {
        clip_state.push_layout_clip(node.layout, node.style.corner_radius, matrix)?
    } else {
        clip_state.clone()
    };

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let children = projected_children(
        node,
        world_matrix,
        child_perspective,
        node_sorts_projected_children(node, child_context),
    );
    for entry in children.iter().rev() {
        let child = &node.children[entry.index];
        let child_path = path.with_child(entry.index);
        if let Some(hit) = hit_test_element_path_node_transformed(
            child,
            x,
            y,
            &child_clip_state,
            world_matrix,
            child_perspective,
            child_context,
            &child_path,
        ) {
            return Some(hit);
        }
    }

    contains.then(|| node.element_path.clone().or_else(|| Some(path.clone())))?
}

fn settle_element_interaction<P>(
    scene_provider: &mut P,
    frame: FrameInfo,
    scene: &mut Vec<RenderNode>,
    scrollbar_controller: &mut scrollbar::ScrollbarController,
    mouse_position: Option<(f32, f32)>,
    interactive_left_down: bool,
    press_started: bool,
    interaction: &mut ElementInteractionState,
) -> bool
where
    P: SceneProvider,
{
    let mut press_started = press_started;
    let mut rerendered = false;

    for _ in 0..4 {
        let hovered = mouse_position
            .and_then(|(mouse_x, mouse_y)| hit_test_element_path(scene, mouse_x, mouse_y));
        let next = next_element_interaction_state(
            interaction,
            hovered,
            interactive_left_down,
            press_started,
        );
        press_started = false;

        if next == *interaction {
            break;
        }

        *interaction = next.clone();
        if !scene_provider.set_element_interaction(next) {
            break;
        }

        rerendered = true;
        scene_provider.update(frame.follow_up());
        *scene = scene_provider.capture_scene();
        scrollbar_controller.apply_to_scene(scene);
        scrollbar_controller.handle_pointer(scene, mouse_position, interactive_left_down, false);
    }

    rerendered
}

fn next_element_interaction_state(
    previous: &ElementInteractionState,
    hovered: Option<ElementPath>,
    left_down: bool,
    press_started: bool,
) -> ElementInteractionState {
    let active = if press_started {
        hovered.clone()
    } else if left_down {
        previous.active.clone()
    } else {
        None
    };

    ElementInteractionState { hovered, active }
}

fn layout_contains(layout: LayoutBox, x: f32, y: f32) -> bool {
    x >= layout.x && y >= layout.y && x < layout.x + layout.width && y < layout.y + layout.height
}

#[allow(dead_code)]
fn draw_node_transformed(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    clip_state: &ClipState,
    in_3d_context: bool,
    clear_color: Color,
) {
    draw_node_transformed_internal(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        parent_world_matrix,
        parent_perspective,
        clip_state,
        in_3d_context,
        clear_color,
        GlassRenderMode::Fallback,
        true,
    );
}

fn draw_node_transformed_internal(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    clip_state: &ClipState,
    in_3d_context: bool,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    draw_node_transformed_internal_impl(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        parent_world_matrix,
        parent_perspective,
        clip_state,
        in_3d_context,
        clear_color,
        glass_mode,
        allow_surface_promotion,
        true,
        false,
    );
}

fn draw_node_transformed_in_current_stacking_context(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    clip_state: &ClipState,
    in_3d_context: bool,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
) {
    draw_node_transformed_internal_impl(
        node,
        cached_bounds,
        buffer,
        width,
        height,
        parent_world_matrix,
        parent_perspective,
        clip_state,
        in_3d_context,
        clear_color,
        glass_mode,
        allow_surface_promotion,
        false,
        false,
    );
}

fn draw_node_transformed_internal_impl(
    node: &RenderNode,
    cached_bounds: &CachedSubtreeBounds,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    clip_state: &ClipState,
    in_3d_context: bool,
    clear_color: Color,
    glass_mode: GlassRenderMode,
    allow_surface_promotion: bool,
    draw_deferred_stacking_contexts: bool,
    drawing_blend_group: bool,
) {
    if clip_state.coarse.is_empty()
        || cached_bounds
            .bounds
            .and_then(|bounds| bounds.intersect(clip_state.coarse))
            .is_none()
    {
        return;
    }

    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let Some(matrix) =
        project_world_transform_matrix(node.layout, world_matrix, parent_perspective)
    else {
        return;
    };

    if matrix.is_identity()
        && (clip_state.is_simple() || clip_state.is_unclipped_by_regions(node.layout))
        && !in_3d_context
        && parent_perspective.is_none()
        && !node_requires_projected_path(node)
    {
        draw_node_contents_internal_impl(
            node,
            cached_bounds,
            buffer,
            width,
            height,
            clip_state.coarse,
            parent_perspective,
            in_3d_context,
            clear_color,
            glass_mode,
            allow_surface_promotion,
            draw_deferred_stacking_contexts,
            drawing_blend_group,
        );
        return;
    }

    if !drawing_blend_group
        && blend::needs_group(node, cached_bounds)
        && let Some(bounds) = cached_bounds
            .bounds
            .and_then(|bounds| bounds.intersect(clip_state.coarse))
    {
        blend::draw_group(
            node.style.mix_blend_mode,
            buffer,
            width,
            height,
            bounds,
            |buffer| {
                draw_node_transformed_internal_impl(
                    node,
                    cached_bounds,
                    buffer,
                    width,
                    height,
                    parent_world_matrix,
                    parent_perspective,
                    clip_state,
                    in_3d_context,
                    clear_color,
                    glass_mode,
                    false,
                    draw_deferred_stacking_contexts,
                    true,
                );
            },
        );
        return;
    }

    if allow_surface_promotion
        && !matrix.magnifies()
        && node_can_use_promoted_surface(node, cached_bounds)
    {
        if let Some(surface) = cached_promoted_surface(node, width, height) {
            draw_cached_surface_transformed(
                buffer,
                width,
                height,
                surface.as_ref(),
                matrix,
                clip_state,
            );
            return;
        }
    }

    draw_backdrop_occlusion_transformed(
        node,
        buffer,
        width,
        height,
        matrix,
        clip_state,
        clear_color,
    );

    draw_glass_surface_transformed(node, buffer, width, height, matrix, clip_state, glass_mode);

    backdrop::draw_backdrop_blur_transformed(
        buffer,
        width,
        height,
        node.layout,
        node.style.corner_radius,
        node.style.backdrop_blur_radius,
        matrix,
        clip_state,
    );

    for shadow in &node.style.shadows {
        shadow::draw_shadow_transformed(
            buffer,
            width,
            height,
            node.layout,
            node.style.corner_radius,
            *shadow,
            matrix,
            clip_state,
        );
    }

    if !matches!(node.kind, RenderKind::Text(_)) {
        for shadow in &node.style.filter_drop_shadows {
            shadow::draw_shadow_effect_transformed(
                buffer,
                width,
                height,
                node.layout,
                node.style.corner_radius,
                *shadow,
                node.style.foreground,
                matrix,
                clip_state,
            );
        }
    }

    draw_background_and_border_transformed(node, buffer, width, height, matrix, clip_state);

    for shadow in &node.style.inset_shadows {
        draw_inset_shadow_transformed(
            buffer,
            width,
            height,
            node.layout,
            node.style.corner_radius,
            *shadow,
            matrix,
            clip_state,
        );
    }

    if let RenderKind::Text(content) = &node.kind {
        let text_layout = scrollbar::text_layout(node);
        let text_clip_state = if node.style.overflow.clips_any_axis() || node.scrollbars.is_some() {
            let viewport = scrollbar::text_viewport(node);
            let Some(state) =
                clip_state.push_layout_clip(viewport, cssimpler_core::CornerRadius::ZERO, matrix)
            else {
                return;
            };
            state
        } else {
            clip_state.clone()
        };
        if node
            .text_edit
            .as_ref()
            .is_none_or(|edit| edit.selection.is_none())
        {
            fonts::draw_text_transformed(
                buffer,
                width,
                height,
                text_layout,
                content,
                node.text_layout.as_ref(),
                &node.style,
                matrix,
                &text_clip_state,
            );
        }
        draw_text_edit_decorations_transformed(
            buffer,
            width,
            height,
            text_layout,
            content,
            node.text_layout.as_ref(),
            &node.style,
            node.text_edit.as_ref(),
            matrix,
            &text_clip_state,
        );
    } else if let RenderKind::Svg(scene) = &node.kind {
        svg::draw_svg_scene_transformed(
            buffer,
            width,
            height,
            node.layout,
            scene,
            matrix,
            clip_state,
        );
    } else {
        draw_empty_text_edit_decorations_transformed(
            buffer,
            width,
            height,
            scrollbar::text_layout(node),
            &node.style,
            node.text_edit.as_ref(),
            matrix,
            clip_state,
        );
    }

    let child_clip_state = if node.style.overflow.clips_any_axis() {
        let Some(state) =
            clip_state.push_layout_clip(node.layout, node.style.corner_radius, matrix)
        else {
            return;
        };
        state
    } else {
        clip_state.clone()
    };

    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let sort_by_depth = node_sorts_projected_children(node, child_context);
    let mut deferred = Vec::new();
    if draw_deferred_stacking_contexts && !sort_by_depth {
        let mut order = 0;
        collect_deferred_transformed_render_stacking_contexts(
            node,
            cached_bounds,
            &child_clip_state,
            world_matrix,
            parent_perspective,
            in_3d_context,
            &mut order,
            &mut deferred,
        );
        sort_deferred_transformed_render_contexts(&mut deferred);
    }

    for entry in deferred.iter().filter(|entry| entry.level < 0) {
        draw_deferred_transformed_render_context(
            entry,
            buffer,
            width,
            height,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        );
    }

    let children = projected_children(node, world_matrix, child_perspective, sort_by_depth);
    for entry in children {
        let child = &node.children[entry.index];
        if establishes_stacking_context(child) && !sort_by_depth {
            continue;
        }
        let child_bounds = &cached_bounds.children[entry.index];
        if !node_requires_projected_path(child) {
            draw_node_transformed_in_current_stacking_context(
                child,
                child_bounds,
                buffer,
                width,
                height,
                world_matrix,
                child_perspective,
                &child_clip_state,
                child_context,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        } else {
            draw_node_transformed_internal(
                child,
                child_bounds,
                buffer,
                width,
                height,
                world_matrix,
                child_perspective,
                &child_clip_state,
                child_context,
                clear_color,
                glass_mode,
                allow_surface_promotion,
            );
        }
    }

    scrollbar::draw_scrollbars_transformed(node, buffer, width, height, matrix, clip_state);

    for entry in deferred.iter().filter(|entry| entry.level >= 0) {
        draw_deferred_transformed_render_context(
            entry,
            buffer,
            width,
            height,
            clear_color,
            glass_mode,
            allow_surface_promotion,
        );
    }
}

#[derive(Clone, Debug)]
struct TextRangeSegment {
    #[cfg(test)]
    text: String,
    layout: LayoutBox,
}

fn draw_text_edit_decorations(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    text: &str,
    prepared_text_layout: Option<&PreparedTextLayout>,
    style: &VisualStyle,
    edit: Option<&TextEditDecoration>,
    clip: ClipRect,
) {
    let Some(edit) = edit else {
        return;
    };

    if let Some(selection) = &edit.selection {
        draw_text_selection(
            buffer,
            width,
            height,
            layout,
            text,
            prepared_text_layout,
            style,
            selection,
            edit.backgrounds.as_deref(),
            clip,
        );
        return;
    }

    if let Some(caret) = edit.caret
        && let Some(caret) = text_caret_rect(layout, text, prepared_text_layout, &style.text, caret)
    {
        draw_rounded_rect(
            buffer,
            width,
            height,
            caret,
            CornerRadius::ZERO,
            style.foreground,
            clip,
        );
    }
}

fn draw_empty_text_edit_decorations(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    style: &VisualStyle,
    edit: Option<&TextEditDecoration>,
    clip: ClipRect,
) {
    let Some(edit) = edit else {
        return;
    };
    if edit.selection.is_some() || edit.caret.is_none() {
        return;
    }

    draw_rounded_rect(
        buffer,
        width,
        height,
        empty_text_caret_rect(layout, &style.text),
        CornerRadius::ZERO,
        style.foreground,
        clip,
    );
}

fn draw_text_selection(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    text: &str,
    prepared_text_layout: Option<&PreparedTextLayout>,
    style: &VisualStyle,
    selection: &TextSelectionRange,
    backgrounds: Option<&[cssimpler_core::TextSelectionBackground]>,
    clip: ClipRect,
) {
    let segments = text_range_segments(
        layout,
        text,
        prepared_text_layout,
        &style.text,
        selection.start,
        selection.end,
    );

    let owned_backgrounds;
    let backgrounds = if let Some(backgrounds) = backgrounds {
        backgrounds
    } else {
        owned_backgrounds =
            selection_geometry::local_backgrounds(layout, &segments, style.text.size_px * 0.1);
        &owned_backgrounds
    };
    selection_geometry::paint_background(
        buffer,
        width,
        height,
        layout,
        backgrounds,
        selection.style.background,
        AffineTransform::IDENTITY,
        &ClipState::new(clip),
    );

    let regions: Vec<_> = segments.iter().map(|segment| segment.layout).collect();
    fonts::draw_text_selected(
        buffer,
        width,
        height,
        layout,
        text,
        prepared_text_layout,
        style,
        clip,
        selection.style.foreground,
        &regions,
    );
}

fn draw_text_edit_decorations_transformed(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    text: &str,
    prepared_text_layout: Option<&PreparedTextLayout>,
    style: &VisualStyle,
    edit: Option<&TextEditDecoration>,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let Some(edit) = edit else {
        return;
    };

    if let Some(selection) = &edit.selection {
        draw_text_selection_transformed(
            buffer,
            width,
            height,
            layout,
            text,
            prepared_text_layout,
            style,
            selection,
            edit.backgrounds.as_deref(),
            matrix,
            clip_state,
        );
        return;
    }

    if let Some(caret) = edit.caret
        && let Some(caret) = text_caret_rect(layout, text, prepared_text_layout, &style.text, caret)
    {
        draw_transformed_rounded_rect(
            buffer,
            width,
            height,
            caret,
            CornerRadius::ZERO,
            style.foreground,
            matrix,
            clip_state,
        );
    }
}

fn draw_empty_text_edit_decorations_transformed(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    style: &VisualStyle,
    edit: Option<&TextEditDecoration>,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let Some(edit) = edit else {
        return;
    };
    if edit.selection.is_some() || edit.caret.is_none() {
        return;
    }

    draw_transformed_rounded_rect(
        buffer,
        width,
        height,
        empty_text_caret_rect(layout, &style.text),
        CornerRadius::ZERO,
        style.foreground,
        matrix,
        clip_state,
    );
}

fn draw_text_selection_transformed(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    text: &str,
    prepared_text_layout: Option<&PreparedTextLayout>,
    style: &VisualStyle,
    selection: &TextSelectionRange,
    backgrounds: Option<&[cssimpler_core::TextSelectionBackground]>,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let segments = text_range_segments(
        layout,
        text,
        prepared_text_layout,
        &style.text,
        selection.start,
        selection.end,
    );

    let owned_backgrounds;
    let backgrounds = if let Some(backgrounds) = backgrounds {
        backgrounds
    } else {
        owned_backgrounds =
            selection_geometry::local_backgrounds(layout, &segments, style.text.size_px * 0.1);
        &owned_backgrounds
    };
    selection_geometry::paint_background(
        buffer,
        width,
        height,
        layout,
        backgrounds,
        selection.style.background,
        matrix,
        clip_state,
    );

    let regions: Vec<_> = segments.iter().map(|segment| segment.layout).collect();
    fonts::draw_text_selected_transformed(
        buffer,
        width,
        height,
        layout,
        text,
        prepared_text_layout,
        style,
        matrix,
        clip_state,
        selection.style.foreground,
        &regions,
    );
}

fn text_range_segments(
    layout: LayoutBox,
    text: &str,
    prepared_text_layout: Option<&PreparedTextLayout>,
    style: &TextStyle,
    start: usize,
    end: usize,
) -> Vec<TextRangeSegment> {
    let start = clamp_to_char_boundary(text, start.min(end));
    let end = clamp_to_char_boundary(text, end.max(start));
    if start == end {
        return Vec::new();
    }

    let owned_layout;
    let text_layout = if let Some(prepared) = prepared_text_layout {
        &prepared.layout
    } else {
        owned_layout = layout_text_block(text, style, Some(layout.width.max(1.0)));
        &owned_layout
    };

    let spans = text_edit::source_spans(text, style, text_layout);
    let display_style = text_edit::display_style(style);
    let mut segments = Vec::new();
    for (line_index, line) in text_layout.lines.iter().enumerate() {
        let selected: Vec<_> = spans[line_index]
            .iter()
            .filter(|span| span.source_end > start && span.source_start < end)
            .collect();
        let (Some(first), Some(last)) = (selected.first(), selected.last()) else {
            continue;
        };
        let stops = fonts::line_caret_stops(&line.text, &display_style);
        let start_x = stops
            .iter()
            .rev()
            .find(|stop| stop.byte_index <= first.display_start)
            .map_or(0.0, |stop| stop.offset_px);
        let end_x = stops
            .iter()
            .find(|stop| stop.byte_index >= last.display_end)
            .map_or(line.width, |stop| stop.offset_px);
        let selected_width = end_x - start_x;
        if selected_width > f32::EPSILON {
            let x = aligned_text_line_start_x(layout, line.width, style.text_align) + start_x;
            let y = layout.y + line_index as f32 * text_layout.line_height;
            segments.push(TextRangeSegment {
                #[cfg(test)]
                text: line.text[first.display_start..last.display_end].to_owned(),
                layout: LayoutBox::new(x, y, selected_width, text_layout.line_height),
            });
        }
    }

    segments
}

fn text_caret_rect(
    layout: LayoutBox,
    text: &str,
    prepared_text_layout: Option<&PreparedTextLayout>,
    style: &TextStyle,
    caret: usize,
) -> Option<LayoutBox> {
    let caret = clamp_to_char_boundary(text, caret);
    let owned_layout;
    let text_layout = if let Some(prepared) = prepared_text_layout {
        &prepared.layout
    } else {
        owned_layout = layout_text_block(text, style, Some(layout.width.max(1.0)));
        &owned_layout
    };

    if text_layout.lines.is_empty() {
        return Some(empty_text_caret_rect(layout, style));
    }

    let spans = text_edit::source_spans(text, style, text_layout);
    let display_style = text_edit::display_style(style);
    for (line_index, line) in text_layout.lines.iter().enumerate() {
        let source_end = spans[line_index].last().map_or(0, |span| span.source_end);
        if caret <= source_end || line_index + 1 == text_layout.lines.len() {
            let display_caret = spans[line_index]
                .iter()
                .find(|span| span.source_start >= caret)
                .map_or(line.text.len(), |span| span.display_start);
            let stops = fonts::line_caret_stops(&line.text, &display_style);
            let offset = stops
                .iter()
                .find(|stop| stop.byte_index >= display_caret)
                .map_or(line.width, |stop| stop.offset_px);
            let x = aligned_text_line_start_x(layout, line.width, style.text_align) + offset;
            let y = layout.y + line_index as f32 * text_layout.line_height;
            return Some(LayoutBox::new(x, y, 1.0, text_layout.line_height));
        }
    }

    None
}

fn empty_text_caret_rect(layout: LayoutBox, style: &TextStyle) -> LayoutBox {
    LayoutBox::new(layout.x, layout.y, 1.0, style.resolved_line_height_px())
}

fn aligned_text_line_start_x(layout: LayoutBox, line_width: f32, text_align: TextAlign) -> f32 {
    match text_align {
        TextAlign::Start | TextAlign::Left => layout.x,
        TextAlign::Center => layout.x + (layout.width - line_width) * 0.5,
        TextAlign::Right | TextAlign::End => layout.x + layout.width - line_width,
    }
}

fn clamp_to_char_boundary(value: &str, cursor: usize) -> usize {
    if cursor >= value.len() {
        return value.len();
    }
    if value.is_char_boundary(cursor) {
        return cursor;
    }

    let mut clamped = cursor;
    while clamped > 0 && !value.is_char_boundary(clamped) {
        clamped -= 1;
    }
    clamped
}

fn draw_background_and_border(
    node: &RenderNode,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
) {
    if node.style.native_material != NativeMaterial::Glass {
        if let Some(background) = node.style.background {
            if !draw_axis_aligned_opaque_rect(
                buffer,
                width,
                height,
                node.layout,
                node.style.corner_radius,
                background,
                clip,
            ) {
                draw_rounded_rect(
                    buffer,
                    width,
                    height,
                    node.layout,
                    node.style.corner_radius,
                    background,
                    clip,
                );
            }
        }

        image::draw(
            buffer,
            width,
            height,
            node.layout,
            node.style.corner_radius,
            &node.style.raster_background,
            transform::AffineTransform::IDENTITY,
            &transform::ClipState::new(clip),
        );
        for layer in node.style.background_layers.iter().rev() {
            draw_background_layer(
                buffer,
                width,
                height,
                node.layout,
                node.style.corner_radius,
                layer,
                clip,
            );
        }
    }

    if !node.style.border.widths.is_zero() {
        let inner_layout = inset_layout(node.layout, node.style.border.widths);
        let inner_radius = inset_corner_radius(
            node.layout,
            node.style.corner_radius,
            node.style.border.widths,
        );
        match node.style.border.line_style {
            BorderLineStyle::Solid => {
                if !draw_axis_aligned_opaque_ring(
                    buffer,
                    width,
                    height,
                    node.layout,
                    node.style.corner_radius,
                    Some((inner_layout, inner_radius)),
                    node.style.border.color,
                    clip,
                ) {
                    draw_rounded_ring(
                        buffer,
                        width,
                        height,
                        node.layout,
                        node.style.corner_radius,
                        Some((inner_layout, inner_radius)),
                        node.style.border.color,
                        clip,
                    );
                }
            }
            BorderLineStyle::Dashed => {
                draw_dashed_rounded_ring(
                    buffer,
                    width,
                    height,
                    node.layout,
                    node.style.corner_radius,
                    Some((inner_layout, inner_radius)),
                    node.style.border.color,
                    clip,
                );
            }
        }
    }
}

fn draw_background_and_border_transformed(
    node: &RenderNode,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    if matrix.is_identity()
        && (clip_state.is_simple() || clip_state.is_unclipped_by_regions(node.layout))
    {
        draw_background_and_border(node, buffer, width, height, clip_state.coarse);
        return;
    }

    if node.style.native_material != NativeMaterial::Glass {
        if let Some(background) = node.style.background {
            draw_transformed_rounded_rect(
                buffer,
                width,
                height,
                node.layout,
                node.style.corner_radius,
                background,
                matrix,
                clip_state,
            );
        }

        image::draw(
            buffer,
            width,
            height,
            node.layout,
            node.style.corner_radius,
            &node.style.raster_background,
            matrix,
            clip_state,
        );
        for layer in node.style.background_layers.iter().rev() {
            gradient::draw_background_layer_transformed(
                buffer,
                width,
                height,
                node.layout,
                node.style.corner_radius,
                layer,
                matrix,
                clip_state,
            );
        }
    }

    if !node.style.border.widths.is_zero() {
        let inner_layout = inset_layout(node.layout, node.style.border.widths);
        let inner_radius = inset_corner_radius(
            node.layout,
            node.style.corner_radius,
            node.style.border.widths,
        );
        match node.style.border.line_style {
            BorderLineStyle::Solid => {
                draw_transformed_rounded_ring(
                    buffer,
                    width,
                    height,
                    node.layout,
                    node.style.corner_radius,
                    Some((inner_layout, inner_radius)),
                    node.style.border.color,
                    matrix,
                    clip_state,
                );
            }
            BorderLineStyle::Dashed => {
                draw_transformed_dashed_rounded_ring(
                    buffer,
                    width,
                    height,
                    node.layout,
                    node.style.corner_radius,
                    Some((inner_layout, inner_radius)),
                    node.style.border.color,
                    matrix,
                    clip_state,
                );
            }
        }
    }
}

fn node_fill_layout_and_radius(node: &RenderNode) -> (LayoutBox, cssimpler_core::CornerRadius) {
    if node.style.border.widths.is_zero() {
        (node.layout, node.style.corner_radius)
    } else {
        (
            inset_layout(node.layout, node.style.border.widths),
            inset_corner_radius(
                node.layout,
                node.style.corner_radius,
                node.style.border.widths,
            ),
        )
    }
}

fn draw_backdrop_occlusion(
    node: &RenderNode,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    clear_color: Color,
) {
    if node.style.backdrop_occlusion != BackdropOcclusion::Scene {
        return;
    }

    clear_rounded_rect_to_scene(
        buffer,
        width,
        height,
        node.layout,
        node.style.corner_radius,
        clip,
        clear_color,
    );
}

fn draw_backdrop_occlusion_transformed(
    node: &RenderNode,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    matrix: AffineTransform,
    clip_state: &ClipState,
    clear_color: Color,
) {
    if node.style.backdrop_occlusion != BackdropOcclusion::Scene {
        return;
    }

    clear_transformed_rounded_rect_to_scene(
        buffer,
        width,
        height,
        node.layout,
        node.style.corner_radius,
        matrix,
        clip_state,
        clear_color,
    );
}

const DEFAULT_GLASS_FALLBACK_TINT: Color = Color::rgba(245, 250, 255, 96);

fn glass_tint_or_default(node: &RenderNode) -> Color {
    node.style.glass_tint.unwrap_or(DEFAULT_GLASS_FALLBACK_TINT)
}

fn draw_glass_surface(
    node: &RenderNode,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    glass_mode: GlassRenderMode,
) {
    if node.style.native_material != NativeMaterial::Glass {
        return;
    }

    let (fill_layout, fill_radius) = node_fill_layout_and_radius(node);
    match glass_mode {
        GlassRenderMode::Native => {
            clear_rounded_rect_to_transparent(
                buffer,
                width,
                height,
                fill_layout,
                fill_radius,
                clip,
            );
        }
        GlassRenderMode::NativeWithTint => {
            fill_rounded_rect_with_native_glass_tint(
                buffer,
                width,
                height,
                fill_layout,
                fill_radius,
                glass_tint_or_default(node),
                clip,
            );
        }
        GlassRenderMode::Fallback => {
            draw_rounded_rect(
                buffer,
                width,
                height,
                fill_layout,
                fill_radius,
                glass_tint_or_default(node),
                clip,
            );
        }
    }
}

fn draw_glass_surface_transformed(
    node: &RenderNode,
    buffer: &mut [u32],
    width: usize,
    height: usize,
    matrix: AffineTransform,
    clip_state: &ClipState,
    glass_mode: GlassRenderMode,
) {
    if node.style.native_material != NativeMaterial::Glass {
        return;
    }

    let (fill_layout, fill_radius) = node_fill_layout_and_radius(node);
    match glass_mode {
        GlassRenderMode::Native => clear_transformed_rounded_rect_to_transparent(
            buffer,
            width,
            height,
            fill_layout,
            fill_radius,
            matrix,
            clip_state,
        ),
        GlassRenderMode::NativeWithTint => fill_transformed_rounded_rect_with_native_glass_tint(
            buffer,
            width,
            height,
            fill_layout,
            fill_radius,
            glass_tint_or_default(node),
            matrix,
            clip_state,
        ),
        GlassRenderMode::Fallback => draw_transformed_rounded_rect(
            buffer,
            width,
            height,
            fill_layout,
            fill_radius,
            glass_tint_or_default(node),
            matrix,
            clip_state,
        ),
    }
}

fn fill_rounded_rect_with_native_glass_tint(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    tint: Color,
    clip: ClipRect,
) {
    let Some(bounds) = layout_clip(layout).intersect(clip) else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };

    let tint_alpha = tint.a;
    let tint = pack_rgba(tint);
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    if row_start >= row_end {
        return;
    }

    if radius == cssimpler_core::CornerRadius::ZERO {
        for y in row_start..row_end {
            let local_row_start = (y as usize - rows.start) * width;
            let start = local_row_start + x0 as usize;
            let end = local_row_start + x1 as usize;
            buffer[start..end].fill(tint);
            fill_current_alpha_span(start, end - start, tint_alpha);
        }
        return;
    }

    for y in row_start..row_end {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            if rounded_rect_coverage(layout, radius, clip, x, y) >= 128 {
                let index = local_row_start + x as usize;
                buffer[index] = tint;
                set_current_alpha_at(index, tint_alpha);
            }
        }
    }
}

fn fill_transformed_rounded_rect_with_native_glass_tint(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    tint: Color,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_layout_bounds(layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };

    let tint_alpha = tint.a;
    let tint = pack_rgba(tint);
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    for y in row_start..row_end {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            if transformed_rounded_rect_coverage(layout, radius, inverse, clip_state, x, y) >= 128 {
                let index = local_row_start + x as usize;
                buffer[index] = tint;
                set_current_alpha_at(index, tint_alpha);
            }
        }
    }
}

fn clear_rounded_rect_to_transparent(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    clip: ClipRect,
) {
    let Some(bounds) = layout_clip(layout).intersect(clip) else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };

    let clear = pack_transparent();
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    if row_start >= row_end {
        return;
    }

    if radius == cssimpler_core::CornerRadius::ZERO {
        for y in row_start..row_end {
            let local_row_start = (y as usize - rows.start) * width;
            let start = local_row_start + x0 as usize;
            let end = local_row_start + x1 as usize;
            buffer[start..end].fill(clear);
            fill_current_alpha_span(start, end - start, 0);
        }
        return;
    }

    for y in row_start..row_end {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            if rounded_rect_coverage(layout, radius, clip, x, y) >= 128 {
                let index = local_row_start + x as usize;
                buffer[index] = clear;
                set_current_alpha_at(index, 0);
            }
        }
    }
}

fn clear_rounded_rect_to_scene(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    clip: ClipRect,
    clear_color: Color,
) {
    let Some(bounds) = layout_clip(layout).intersect(clip) else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };

    let clear = pack_rgba(clear_color);
    let clear = if render_alpha_target_active() {
        pack_transparent()
    } else {
        clear
    };
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    if row_start >= row_end {
        return;
    }

    if radius == cssimpler_core::CornerRadius::ZERO {
        for y in row_start..row_end {
            let local_row_start = (y as usize - rows.start) * width;
            let start = local_row_start + x0 as usize;
            let end = local_row_start + x1 as usize;
            buffer[start..end].fill(clear);
            fill_current_alpha_span(
                start,
                end - start,
                if render_alpha_target_active() {
                    0
                } else {
                    u8::MAX
                },
            );
        }
        return;
    }

    for y in row_start..row_end {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            if rounded_rect_coverage(layout, radius, clip, x, y) >= 128 {
                let index = local_row_start + x as usize;
                buffer[index] = clear;
                set_current_alpha_at(
                    index,
                    if render_alpha_target_active() {
                        0
                    } else {
                        u8::MAX
                    },
                );
            }
        }
    }
}

fn clear_transformed_rounded_rect_to_transparent(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_layout_bounds(layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };

    let clear = pack_transparent();
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    for y in row_start..row_end {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            if transformed_rounded_rect_coverage(layout, radius, inverse, clip_state, x, y) >= 128 {
                let index = local_row_start + x as usize;
                buffer[index] = clear;
                set_current_alpha_at(index, 0);
            }
        }
    }
}

fn clear_transformed_rounded_rect_to_scene(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    matrix: AffineTransform,
    clip_state: &ClipState,
    clear_color: Color,
) {
    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_layout_bounds(layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };

    let clear = pack_rgba(clear_color);
    let clear = if render_alpha_target_active() {
        pack_transparent()
    } else {
        clear
    };
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    for y in row_start..row_end {
        let local_row_start = (y as usize - rows.start) * width;
        for x in x0..x1 {
            if transformed_rounded_rect_coverage(layout, radius, inverse, clip_state, x, y) >= 128 {
                let index = local_row_start + x as usize;
                buffer[index] = clear;
                set_current_alpha_at(
                    index,
                    if render_alpha_target_active() {
                        0
                    } else {
                        u8::MAX
                    },
                );
            }
        }
    }
}

fn draw_transformed_rounded_rect(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: cssimpler_core::CornerRadius,
    color: Color,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    if color.a == 0 {
        return;
    }

    if clip_state.is_simple()
        && let Some(scale) = matrix.uniform_scale()
    {
        let layout = matrix.scaled_layout(layout);
        let radius = dpi::scaled_radius(radius, scale);
        if !draw_axis_aligned_opaque_rect(
            buffer,
            width,
            height,
            layout,
            radius,
            color,
            clip_state.coarse,
        ) {
            draw_rounded_rect(
                buffer,
                width,
                height,
                layout,
                radius,
                color,
                clip_state.coarse,
            );
        }
        return;
    }

    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_layout_bounds(layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };
    let prepared = PreparedBlendColor::new(color);
    let rows = current_render_buffer_rows();
    let row_start = y0.max(rows.start.min(height) as i32);
    let row_end = y1.min(rows.end.min(height) as i32);
    if row_start >= row_end || x0 >= x1 {
        return;
    }

    if color.a == 255 {
        let packed = prepared.packed;
        for y in row_start..row_end {
            let row_offset = (y as usize - rows.start) * width;
            for x in x0..x1 {
                let coverage =
                    transformed_rounded_rect_coverage(layout, radius, inverse, clip_state, x, y);
                if coverage == 255 {
                    buffer[row_offset + x as usize] = packed;
                } else if coverage > 0 {
                    blend_prepared_pixel_with_coverage(
                        buffer, width, height, x, y, prepared, color.a, coverage,
                    );
                }
            }
        }
    } else {
        for y in row_start..row_end {
            for x in x0..x1 {
                let coverage =
                    transformed_rounded_rect_coverage(layout, radius, inverse, clip_state, x, y);
                if coverage == 0 {
                    continue;
                }
                blend_prepared_pixel_with_coverage(
                    buffer, width, height, x, y, prepared, color.a, coverage,
                );
            }
        }
    }
}

fn draw_transformed_rounded_ring(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    outer_layout: LayoutBox,
    outer_radius: cssimpler_core::CornerRadius,
    inner: Option<(LayoutBox, cssimpler_core::CornerRadius)>,
    color: Color,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    if color.a == 0 {
        return;
    }

    if clip_state.is_simple()
        && let Some(scale) = matrix.uniform_scale()
    {
        let outer_layout = matrix.scaled_layout(outer_layout);
        let outer_radius = dpi::scaled_radius(outer_radius, scale);
        let inner = inner.map(|(layout, radius)| {
            (
                matrix.scaled_layout(layout),
                dpi::scaled_radius(radius, scale),
            )
        });
        if !draw_axis_aligned_opaque_ring(
            buffer,
            width,
            height,
            outer_layout,
            outer_radius,
            inner,
            color,
            clip_state.coarse,
        ) {
            draw_rounded_ring(
                buffer,
                width,
                height,
                outer_layout,
                outer_radius,
                inner,
                color,
                clip_state.coarse,
            );
        }
        return;
    }

    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_layout_bounds(outer_layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };
    let prepared = PreparedBlendColor::new(color);
    let rows = current_render_buffer_rows();
    let row_start = rows.start.min(height) as i32;
    let row_end = rows.end.min(height) as i32;
    for y in y0.max(row_start)..y1.min(row_end) {
        for x in x0..x1 {
            let coverage = transformed_rounded_ring_coverage(
                outer_layout,
                outer_radius,
                inner,
                inverse,
                clip_state,
                x,
                y,
            );
            if coverage == 0 {
                continue;
            }
            blend_prepared_pixel_with_coverage(
                buffer, width, height, x, y, prepared, color.a, coverage,
            );
        }
    }
}

fn draw_transformed_dashed_rounded_ring(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    outer_layout: LayoutBox,
    outer_radius: cssimpler_core::CornerRadius,
    inner: Option<(LayoutBox, cssimpler_core::CornerRadius)>,
    color: Color,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    if color.a == 0 {
        return;
    }

    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some(bounds) = transform_layout_bounds(outer_layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(bounds, width, height) else {
        return;
    };
    let prepared = PreparedBlendColor::new(color);
    let rows = current_render_buffer_rows();
    let row_start = rows.start.min(height) as i32;
    let row_end = rows.end.min(height) as i32;
    for y in y0.max(row_start)..y1.min(row_end) {
        for x in x0..x1 {
            let coverage = transformed_dashed_rounded_ring_coverage(
                outer_layout,
                outer_radius,
                inner,
                inverse,
                clip_state,
                x,
                y,
            );
            if coverage == 0 {
                continue;
            }
            blend_prepared_pixel_with_coverage(
                buffer, width, height, x, y, prepared, color.a, coverage,
            );
        }
    }
}

struct SceneDiff {
    dirty_regions: Vec<ClipRect>,
    current_bounds: CachedSceneBounds,
}

fn prepare_scene_diff(previous_scene: &[RenderNode], scene: &[RenderNode]) -> SceneDiff {
    prepare_scene_diff_with_previous_bounds(previous_scene, None, scene)
}

fn prepare_scene_diff_with_previous_bounds(
    previous_scene: &[RenderNode],
    previous_bounds: Option<&CachedSceneBounds>,
    scene: &[RenderNode],
) -> SceneDiff {
    let computed_previous_bounds;
    let previous_bounds_ref = match previous_bounds {
        Some(bounds) => bounds,
        None => {
            computed_previous_bounds = cache_scene_subtree_bounds(previous_scene);
            &computed_previous_bounds
        }
    };
    let current_bounds = cache_scene_subtree_bounds(scene);
    let mut dirty_regions = Vec::new();
    let _ = collect_scene_dirty_regions(
        previous_scene,
        &previous_bounds_ref.roots,
        scene,
        &current_bounds.roots,
        &mut dirty_regions,
    );
    SceneDiff {
        dirty_regions,
        current_bounds,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn dirty_regions_between_scenes(
    previous_scene: &[RenderNode],
    scene: &[RenderNode],
) -> Vec<ClipRect> {
    prepare_scene_diff(previous_scene, scene).dirty_regions
}

fn collect_scene_dirty_regions(
    previous_scene: &[RenderNode],
    previous_bounds: &[CachedSubtreeBounds],
    scene: &[RenderNode],
    current_bounds: &[CachedSubtreeBounds],
    dirty_regions: &mut Vec<ClipRect>,
) -> bool {
    let count = previous_scene.len().max(scene.len());
    let mut matched = previous_scene.len() == scene.len();

    for index in 0..count {
        match (
            previous_scene.get(index),
            previous_bounds.get(index),
            scene.get(index),
            current_bounds.get(index),
        ) {
            (Some(previous), Some(previous_bounds), Some(current), Some(current_bounds)) => {
                matched &= collect_node_dirty_regions(
                    previous,
                    previous_bounds,
                    current,
                    current_bounds,
                    dirty_regions,
                );
            }
            (Some(_previous), Some(previous_bounds), None, None) => {
                push_cached_subtree_dirty_region(previous_bounds, dirty_regions);
                matched = false;
            }
            (None, None, Some(_current), Some(current_bounds)) => {
                push_cached_subtree_dirty_region(current_bounds, dirty_regions);
                matched = false;
            }
            _ => matched = false,
        }
    }

    matched
}

fn collect_node_dirty_regions(
    previous: &RenderNode,
    previous_bounds: &CachedSubtreeBounds,
    current: &RenderNode,
    current_bounds: &CachedSubtreeBounds,
    dirty_regions: &mut Vec<ClipRect>,
) -> bool {
    if node_requires_projected_path(previous) || node_requires_projected_path(current) {
        return collect_projected_node_dirty_regions(
            previous,
            previous_bounds,
            current,
            current_bounds,
            dirty_regions,
        );
    }

    let own_matches = render_nodes_match_own_visuals(previous, current);
    let can_tighten_own_dirty = can_tighten_own_dirty_region(previous, current);

    if own_matches {
        let start_len = dirty_regions.len();
        let children_match = collect_scene_dirty_regions(
            &previous.children,
            &previous_bounds.children,
            &current.children,
            &current_bounds.children,
            dirty_regions,
        );
        if children_match {
            return true;
        }
        maybe_collapse_branch_dirty_regions(
            previous_bounds.bounds,
            current_bounds.bounds,
            dirty_regions,
            start_len,
        );
        return false;
    }

    if !can_tighten_own_dirty {
        push_dirty_region(
            union_optional_bounds(previous_bounds.bounds, current_bounds.bounds),
            dirty_regions,
        );
        return false;
    }

    let start_len = dirty_regions.len();
    let children_match = collect_scene_dirty_regions(
        &previous.children,
        &previous_bounds.children,
        &current.children,
        &current_bounds.children,
        dirty_regions,
    );
    let own_union = union_optional_bounds(previous_bounds.own_bounds, current_bounds.own_bounds);
    if let Some(own_clip) = own_union {
        let mut i = start_len;
        while i < dirty_regions.len() {
            if own_clip.contains_rect(dirty_regions[i]) {
                dirty_regions.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }
    push_dirty_region(own_union, dirty_regions);
    if !children_match {
        maybe_collapse_branch_dirty_regions(
            previous_bounds.bounds,
            current_bounds.bounds,
            dirty_regions,
            start_len,
        );
    }
    false
}

fn collect_projected_node_dirty_regions(
    previous: &RenderNode,
    previous_bounds: &CachedSubtreeBounds,
    current: &RenderNode,
    current_bounds: &CachedSubtreeBounds,
    dirty_regions: &mut Vec<ClipRect>,
) -> bool {
    if !can_descend_projected_dirty_regions(previous, previous_bounds, current, current_bounds) {
        push_dirty_region(
            union_optional_bounds(previous_bounds.bounds, current_bounds.bounds),
            dirty_regions,
        );
        return false;
    }

    let start_len = dirty_regions.len();
    let children_match = collect_scene_dirty_regions(
        &previous.children,
        &previous_bounds.children,
        &current.children,
        &current_bounds.children,
        dirty_regions,
    );
    push_dirty_region(
        projected_leaf_dirty_region(previous, previous_bounds, current, current_bounds),
        dirty_regions,
    );

    if children_match && dirty_regions.len() == start_len {
        return true;
    }

    if !children_match {
        maybe_collapse_branch_dirty_regions(
            previous_bounds.bounds,
            current_bounds.bounds,
            dirty_regions,
            start_len,
        );
    }
    false
}

fn can_descend_projected_dirty_regions(
    previous: &RenderNode,
    previous_bounds: &CachedSubtreeBounds,
    current: &RenderNode,
    current_bounds: &CachedSubtreeBounds,
) -> bool {
    render_nodes_match_own_visuals_ignoring_projection(previous, current)
        && projected_subtree_structure_is_stable(previous, current)
        && projected_projection_context_is_stable(previous, current)
        && !projected_branch_has_depth_ordering_risk(
            previous,
            previous_bounds,
            current,
            current_bounds,
        )
}

fn projected_subtree_structure_is_stable(previous: &RenderNode, current: &RenderNode) -> bool {
    previous.children.len() == current.children.len()
}

fn projected_projection_context_is_stable(previous: &RenderNode, current: &RenderNode) -> bool {
    previous.layout == current.layout
        && previous.content_inset == current.content_inset
        && previous.scrollbars == current.scrollbars
        && previous.style.overflow == current.style.overflow
        && previous.style.perspective == current.style.perspective
        && previous.style.transform_style == current.style.transform_style
        && (previous.style.transform == current.style.transform
            || (previous.children.is_empty() && current.children.is_empty()))
}

fn projected_branch_has_depth_ordering_risk(
    previous: &RenderNode,
    previous_bounds: &CachedSubtreeBounds,
    current: &RenderNode,
    current_bounds: &CachedSubtreeBounds,
) -> bool {
    previous.children.len().max(current.children.len()) > 1
        && (previous_bounds.subtree_uses_depth || current_bounds.subtree_uses_depth)
}

fn projected_leaf_dirty_region(
    previous: &RenderNode,
    previous_bounds: &CachedSubtreeBounds,
    current: &RenderNode,
    current_bounds: &CachedSubtreeBounds,
) -> Option<ClipRect> {
    if !previous.children.is_empty() || !current.children.is_empty() {
        return None;
    }

    if previous.style.transform == current.style.transform {
        return None;
    }

    union_optional_bounds(previous_bounds.bounds, current_bounds.bounds)
}

fn push_cached_subtree_dirty_region(
    cached_bounds: &CachedSubtreeBounds,
    dirty_regions: &mut Vec<ClipRect>,
) {
    push_dirty_region(cached_bounds.bounds, dirty_regions);
}

fn can_tighten_own_dirty_region(previous: &RenderNode, current: &RenderNode) -> bool {
    previous.kind == current.kind
        && previous.children.len() == current.children.len()
        && previous.scrollbars == current.scrollbars
        && previous.style.overflow == current.style.overflow
        && previous.style.positioned == current.style.positioned
        && previous.style.z_index == current.style.z_index
}

fn push_dirty_region(region: Option<ClipRect>, dirty_regions: &mut Vec<ClipRect>) {
    if let Some(region) = region
        && !region.is_empty()
    {
        dirty_regions.push(region);
    }
}

fn maybe_collapse_branch_dirty_regions(
    previous_bounds: Option<ClipRect>,
    current_bounds: Option<ClipRect>,
    dirty_regions: &mut Vec<ClipRect>,
    start_len: usize,
) {
    let descendant_count = dirty_regions.len().saturating_sub(start_len);
    if descendant_count < DIRTY_BRANCH_COLLAPSE_THRESHOLD {
        return;
    }

    let Some(branch_bounds) = union_optional_bounds(previous_bounds, current_bounds) else {
        return;
    };

    let branch_area = branch_bounds.area();
    if branch_area > MAX_BRANCH_COLLAPSE_AREA {
        return;
    }

    let descendant_area: f32 = dirty_regions[start_len..]
        .iter()
        .filter_map(|region| region.intersect(branch_bounds))
        .map(ClipRect::area)
        .sum();

    if descendant_area <= f32::EPSILON {
        return;
    }

    let wasted_area = (branch_area - descendant_area).max(0.0);
    if wasted_area > MAX_BRANCH_COLLAPSE_WASTED_PIXELS
        || branch_area > descendant_area * DIRTY_BRANCH_COLLAPSE_MAX_AREA_RATIO
    {
        return;
    }

    dirty_regions.truncate(start_len);
    dirty_regions.push(branch_bounds);
}

fn coalesce_dirty_regions(dirty_regions: &mut Vec<ClipRect>) {
    coalesce_dirty_regions_where(dirty_regions, should_merge_dirty_regions);
}

fn coalesce_nearby_dirty_regions(dirty_regions: &mut Vec<ClipRect>) {
    coalesce_dirty_regions_where(dirty_regions, should_merge_nearby_dirty_regions);
}

fn coalesce_dirty_regions_where(
    dirty_regions: &mut Vec<ClipRect>,
    should_merge: impl Fn(ClipRect, ClipRect) -> bool,
) {
    let mut index = 0;
    while index < dirty_regions.len() {
        let mut merged = false;
        let mut other_index = index + 1;
        while other_index < dirty_regions.len() {
            if should_merge(dirty_regions[index], dirty_regions[other_index]) {
                dirty_regions[index] = dirty_regions[index].union(dirty_regions[other_index]);
                dirty_regions.swap_remove(other_index);
                merged = true;
            } else {
                other_index += 1;
            }
        }

        if merged {
            index = 0;
        } else {
            index += 1;
        }
    }
}

fn should_merge_nearby_dirty_regions(left: ClipRect, right: ClipRect) -> bool {
    if left.overlaps_or_touches(right) {
        return should_merge_dirty_regions(left, right);
    }

    let horizontal_gap = if left.x1 < right.x0 {
        right.x0 - left.x1
    } else if right.x1 < left.x0 {
        left.x0 - right.x1
    } else {
        0.0
    };
    let overlaps_vertically = left.y0 < right.y1 && right.y0 < left.y1;
    if !overlaps_vertically || horizontal_gap > DIRTY_REGION_NEARBY_GAP {
        return false;
    }

    let union = left.union(right);
    let combined_area = left.area() + right.area();
    let wasted_area = (union.area() - combined_area).max(0.0);
    union.area() <= MAX_MERGED_DIRTY_REGION_AREA
        && union.area() <= combined_area * DIRTY_REGION_COALESCE_MAX_EXPANSION_RATIO
        && wasted_area <= MAX_MERGE_WASTED_PIXELS
}

fn should_merge_dirty_regions(left: ClipRect, right: ClipRect) -> bool {
    if !left.overlaps_or_touches(right) {
        return false;
    }

    let left_area = left.area();
    let right_area = right.area();
    let min_area = left_area.min(right_area);
    if min_area <= f32::EPSILON {
        return true;
    }

    let union = left.union(right);
    let union_area = union.area();
    let combined_area = left_area + right_area;

    if union_area <= combined_area {
        return true;
    }

    if union_area > MAX_MERGED_DIRTY_REGION_AREA {
        return false;
    }

    // Check 1: Relative expansion ratio
    if union_area > combined_area * DIRTY_REGION_COALESCE_MAX_EXPANSION_RATIO {
        return false;
    }

    // Check 2: Absolute and relative wasted area
    let intersection_area = left.intersect(right).map(|i| i.area()).unwrap_or(0.0);
    let wasted_area = (union_area - (combined_area - intersection_area)).max(0.0);

    if intersection_area >= min_area * 0.75 && union_area <= MAX_MERGED_DIRTY_REGION_AREA {
        return true;
    }

    if wasted_area > MAX_MERGE_WASTED_PIXELS || wasted_area > min_area * MAX_WASTE_TO_MIN_AREA_RATIO
    {
        return false;
    }

    // Check 3: Dimension mismatch (e.g., full-width header vs small tile)
    let left_w = left.width();
    let right_w = right.width();
    let left_h = left.height();
    let right_h = right.height();
    let width_ratio = left_w.max(right_w) / left_w.min(right_w).max(1.0);
    let height_ratio = left_h.max(right_h) / left_h.min(right_h).max(1.0);
    if width_ratio > MAX_DIMENSION_MISMATCH_RATIO || height_ratio > MAX_DIMENSION_MISMATCH_RATIO {
        return false;
    }

    true
}

fn should_full_redraw(
    dirty_region_count: usize,
    dirty_pixels: usize,
    scene_node_count: usize,
    incremental_scene_passes: usize,
    width: usize,
    height: usize,
) -> Option<FramePaintReason> {
    if dirty_region_count > MAX_INCREMENTAL_DIRTY_REGIONS {
        return Some(FramePaintReason::DirtyRegionLimit);
    }

    let full_pixels = width.saturating_mul(height);
    if full_pixels > 0 {
        let dirty_ratio = dirty_pixels as f32 / full_pixels as f32;
        if dirty_ratio > MAX_INCREMENTAL_DIRTY_AREA_RATIO
            && (dirty_region_count > 1
                || dirty_ratio > SINGLE_REGION_MAX_INCREMENTAL_DIRTY_AREA_RATIO)
        {
            return Some(FramePaintReason::DirtyAreaLimit);
        }

        let traversal_cost = scene_node_count
            .max(1)
            .saturating_mul(SCENE_TRAVERSAL_COST_PER_NODE);
        let incremental_cost = dirty_pixels
            .saturating_mul(2)
            .saturating_add(traversal_cost.saturating_mul(incremental_scene_passes.max(1)));
        let full_cost = full_pixels.saturating_mul(2).saturating_add(
            traversal_cost.saturating_mul(full_redraw_worker_count(width, height).max(1)),
        );
        if incremental_cost >= full_cost && dirty_ratio >= 0.50 {
            return Some(FramePaintReason::FragmentedDamage);
        }
    }

    None
}

fn clip_rects_pixel_count(clips: &[ClipRect], width: usize, height: usize) -> usize {
    let total: usize = clips
        .iter()
        .filter_map(|clip| clip_pixel_bounds(*clip, width, height))
        .map(|(x0, y0, x1, y1)| (x1 - x0).max(0).saturating_mul((y1 - y0).max(0)) as usize)
        .sum();
    total.min(width.saturating_mul(height))
}

#[allow(dead_code)]
fn subtree_visual_bounds(node: &RenderNode) -> Option<ClipRect> {
    subtree_visual_bounds_with_context(node, TransformMatrix3d::IDENTITY, None, false)
}

#[allow(dead_code)]
fn subtree_visual_bounds_with_context(
    node: &RenderNode,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
) -> Option<ClipRect> {
    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let matrix = project_world_transform_matrix(node.layout, world_matrix, parent_perspective)?;
    let mut bounds = transform_bounds_with_context(
        node_own_visual_bounds_untransformed(node),
        parent_world_matrix,
        node,
        parent_perspective,
    );
    let parent_clip = if node.style.overflow.clips_any_axis() {
        transform_layout_bounds(node.layout, matrix)
    } else {
        None
    };
    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);

    for child in &node.children {
        let Some(mut child_bounds) = subtree_visual_bounds_with_context(
            child,
            world_matrix,
            child_perspective,
            child_context,
        ) else {
            continue;
        };

        if node.style.overflow.clips_any_axis() {
            let Some(clip) = parent_clip else {
                continue;
            };
            let Some(clipped_bounds) = child_bounds.intersect(clip) else {
                continue;
            };
            child_bounds = clipped_bounds;
        }

        bounds = union_optional_bounds(bounds, Some(child_bounds));
    }

    bounds
}

fn cache_scene_subtree_bounds(scene: &[RenderNode]) -> CachedSceneBounds {
    let mut node_count = 0;
    let roots = scene
        .iter()
        .map(|node| {
            cache_subtree_bounds(
                node,
                TransformMatrix3d::IDENTITY,
                None,
                false,
                &mut node_count,
            )
        })
        .collect();
    CachedSceneBounds { roots, node_count }
}

fn cache_subtree_bounds(
    node: &RenderNode,
    parent_world_matrix: TransformMatrix3d,
    parent_perspective: Option<PerspectiveContext>,
    in_3d_context: bool,
    node_count: &mut usize,
) -> CachedSubtreeBounds {
    *node_count = node_count.saturating_add(1);
    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let Some(matrix) =
        project_world_transform_matrix(node.layout, world_matrix, parent_perspective)
    else {
        let child_context = child_3d_context(node, in_3d_context);
        let children = node
            .children
            .iter()
            .map(|child| {
                cache_subtree_bounds(
                    child,
                    parent_world_matrix,
                    active_child_perspective(node, parent_perspective, child_context),
                    child_context,
                    node_count,
                )
            })
            .collect::<Vec<_>>();
        return CachedSubtreeBounds {
            own_bounds: None,
            bounds: None,
            subtree_uses_depth: node.style.transform.uses_depth()
                || node.style.perspective.is_some()
                || children.iter().any(|child| child.subtree_uses_depth),
            subtree_uses_backdrop_blur: node.style.backdrop_blur_radius > 0.0
                || children
                    .iter()
                    .any(|child| child.subtree_uses_backdrop_blur),
            subtree_uses_backdrop_occlusion: node.style.backdrop_occlusion
                == BackdropOcclusion::Scene
                || children
                    .iter()
                    .any(|child| child.subtree_uses_backdrop_occlusion),
            subtree_uses_native_glass: node.style.native_material == NativeMaterial::Glass
                || children.iter().any(|child| child.subtree_uses_native_glass),
            subtree_uses_mix_blend: node.style.mix_blend_mode
                != cssimpler_core::MixBlendMode::Normal
                || children.iter().any(|child| child.subtree_uses_mix_blend),
            children,
        };
    };
    let own_local_bounds = node_own_visual_bounds_untransformed(node);
    let own_bounds = transform_bounds_with_context(
        own_local_bounds,
        parent_world_matrix,
        node,
        parent_perspective,
    );
    let mut bounds = own_bounds;
    let parent_clip = if node.style.overflow.clips_any_axis() {
        transform_layout_bounds(node.layout, matrix)
    } else {
        None
    };
    let child_context = child_3d_context(node, in_3d_context);
    let child_perspective = active_child_perspective(node, parent_perspective, child_context);
    let mut children = Vec::with_capacity(node.children.len());

    for child in &node.children {
        let mut cached_child = cache_subtree_bounds(
            child,
            world_matrix,
            child_perspective,
            child_context,
            node_count,
        );
        if node.style.overflow.clips_any_axis() {
            cached_child.bounds = cached_child
                .bounds
                .and_then(|child_bounds| parent_clip.and_then(|clip| child_bounds.intersect(clip)));
        }
        bounds = union_optional_bounds(bounds, cached_child.bounds);
        children.push(cached_child);
    }

    CachedSubtreeBounds {
        own_bounds,
        bounds,
        subtree_uses_depth: node.style.transform.uses_depth()
            || node.style.perspective.is_some()
            || children.iter().any(|child| child.subtree_uses_depth),
        subtree_uses_backdrop_blur: node.style.backdrop_blur_radius > 0.0
            || children
                .iter()
                .any(|child| child.subtree_uses_backdrop_blur),
        subtree_uses_backdrop_occlusion: node.style.backdrop_occlusion == BackdropOcclusion::Scene
            || children
                .iter()
                .any(|child| child.subtree_uses_backdrop_occlusion),
        subtree_uses_native_glass: node.style.native_material == NativeMaterial::Glass
            || children.iter().any(|child| child.subtree_uses_native_glass),
        subtree_uses_mix_blend: node.style.mix_blend_mode != cssimpler_core::MixBlendMode::Normal
            || children.iter().any(|child| child.subtree_uses_mix_blend),
        children,
    }
}

#[allow(dead_code)]
fn scene_max_backdrop_blur_radius(scene: &[RenderNode]) -> f32 {
    scene
        .iter()
        .map(node_max_backdrop_blur_radius)
        .fold(0.0, f32::max)
}

#[allow(dead_code)]
fn node_max_backdrop_blur_radius(node: &RenderNode) -> f32 {
    node.children
        .iter()
        .map(node_max_backdrop_blur_radius)
        .fold(node.style.backdrop_blur_radius, f32::max)
}

fn cached_bounds_have_visible_backdrop_blur(
    scene: &[RenderNode],
    cached_bounds: &[CachedSubtreeBounds],
    viewport_clip: ClipRect,
) -> bool {
    scene
        .iter()
        .zip(cached_bounds)
        .any(|(node, bounds)| node_has_visible_backdrop_blur(node, bounds, viewport_clip))
}

fn node_has_visible_backdrop_blur(
    node: &RenderNode,
    bounds: &CachedSubtreeBounds,
    viewport_clip: ClipRect,
) -> bool {
    if !bounds.subtree_uses_backdrop_blur {
        return false;
    }
    if bounds
        .bounds
        .and_then(|b| b.intersect(viewport_clip))
        .is_none()
    {
        return false;
    }
    if node.style.backdrop_blur_radius > 0.0 {
        if bounds
            .own_bounds
            .and_then(|b| b.intersect(viewport_clip))
            .is_some()
        {
            return true;
        }
    }
    node.children
        .iter()
        .zip(&bounds.children)
        .any(|(child_node, child_bounds)| {
            node_has_visible_backdrop_blur(child_node, child_bounds, viewport_clip)
        })
}

fn visible_scene_max_backdrop_blur_radius(
    scene: &[RenderNode],
    cached_bounds: &[CachedSubtreeBounds],
    viewport_clip: ClipRect,
) -> f32 {
    scene
        .iter()
        .zip(cached_bounds)
        .map(|(node, bounds)| visible_node_max_backdrop_blur_radius(node, bounds, viewport_clip))
        .fold(0.0, f32::max)
}

fn visible_node_max_backdrop_blur_radius(
    node: &RenderNode,
    bounds: &CachedSubtreeBounds,
    viewport_clip: ClipRect,
) -> f32 {
    if !bounds.subtree_uses_backdrop_blur {
        return 0.0;
    }
    if bounds
        .bounds
        .and_then(|b| b.intersect(viewport_clip))
        .is_none()
    {
        return 0.0;
    }
    let own = if node.style.backdrop_blur_radius > 0.0
        && bounds
            .own_bounds
            .and_then(|b| b.intersect(viewport_clip))
            .is_some()
    {
        node.style.backdrop_blur_radius
    } else {
        0.0
    };
    node.children
        .iter()
        .zip(&bounds.children)
        .map(|(child_node, child_bounds)| {
            visible_node_max_backdrop_blur_radius(child_node, child_bounds, viewport_clip)
        })
        .fold(own, f32::max)
}

#[cfg_attr(not(test), allow(dead_code))]
fn node_visual_bounds(node: &RenderNode) -> Option<ClipRect> {
    transform_bounds_with_context(
        node_own_visual_bounds_untransformed(node),
        TransformMatrix3d::IDENTITY,
        node,
        None,
    )
}

fn node_own_visual_bounds_untransformed(node: &RenderNode) -> Option<ClipRect> {
    let mut bounds = non_empty_layout_clip(node.layout);
    if let Some(edit) = &node.text_edit
        && let Some(selection) = &edit.selection
        && let RenderKind::Text(content) = &node.kind
    {
        let origin = scrollbar::text_layout(node);
        let owned;
        let backgrounds = if let Some(backgrounds) = &edit.backgrounds {
            backgrounds
        } else {
            let segments = text_range_segments(
                origin,
                content,
                node.text_layout.as_ref(),
                &node.style.text,
                selection.start,
                selection.end,
            );
            owned = selection_geometry::local_backgrounds(
                origin,
                &segments,
                node.style.text.size_px * 0.1,
            );
            &owned
        };
        for piece in backgrounds {
            bounds = union_optional_bounds(
                bounds,
                non_empty_layout_clip(selection_geometry::absolute(origin, piece)),
            );
        }
    }

    if matches!(node.kind, RenderKind::Text(_)) && node.style.text_stroke.width > 0.0 {
        bounds = union_optional_bounds(
            bounds,
            text_stroke_bounds(node.layout, node.style.text_stroke),
        );
    }

    for shadow in &node.style.shadows {
        bounds = union_optional_bounds(bounds, shadow_bounds(node.layout, *shadow));
    }

    match &node.kind {
        RenderKind::Text(_) => {
            for shadow in &node.style.text_shadows {
                bounds = union_optional_bounds(bounds, shadow_effect_bounds(node.layout, *shadow));
            }
            for shadow in &node.style.filter_drop_shadows {
                bounds = union_optional_bounds(bounds, shadow_effect_bounds(node.layout, *shadow));
            }
        }
        RenderKind::Container => {
            for shadow in &node.style.filter_drop_shadows {
                bounds = union_optional_bounds(bounds, shadow_effect_bounds(node.layout, *shadow));
            }
        }
        RenderKind::Svg(_) => {
            for shadow in &node.style.filter_drop_shadows {
                bounds = union_optional_bounds(bounds, shadow_effect_bounds(node.layout, *shadow));
            }
        }
    }

    bounds
}

fn transform_bounds_with_context(
    bounds: Option<ClipRect>,
    parent_world_matrix: TransformMatrix3d,
    node: &RenderNode,
    parent_perspective: Option<PerspectiveContext>,
) -> Option<ClipRect> {
    let world_matrix = parent_world_matrix.multiply(node_local_transform_matrix(
        node.layout,
        &node.style.transform,
    ));
    let projected_matrix =
        project_world_transform_matrix(node.layout, world_matrix, parent_perspective)?;
    bounds.and_then(|bounds| transform_clip_rect(bounds, projected_matrix))
}

fn clear_clip(buffer: &mut [u32], width: usize, height: usize, clip: ClipRect, clear_color: Color) {
    clear_clip_packed(
        buffer,
        width,
        height,
        clip,
        pack_rgba(clear_color),
        clear_color.a,
    );
}

fn clear_clip_packed(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    clip: ClipRect,
    clear: u32,
    clear_alpha: u8,
) {
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(clip, width, height) else {
        return;
    };
    let rows = current_render_buffer_rows();
    let row_start = (y0 as usize).max(rows.start);
    let row_end = (y1 as usize).min(rows.end);

    for y in row_start..row_end {
        let local_row_start = (y - rows.start) * width;
        let start = local_row_start + x0 as usize;
        let end = local_row_start + x1 as usize;
        buffer[start..end].fill(clear);
        fill_current_alpha_span(start, end - start, clear_alpha);
    }
}

fn resize_buffer(
    buffer: &mut Vec<u32>,
    width: &mut usize,
    height: &mut usize,
    next_width: usize,
    next_height: usize,
    clear_color: Color,
) {
    let next_width = next_width.max(1);
    let next_height = next_height.max(1);

    if *width == next_width && *height == next_height {
        return;
    }

    *width = next_width;
    *height = next_height;
    buffer.resize(next_width * next_height, pack_rgba(clear_color));
}

fn full_redraw_worker_count(width: usize, height: usize) -> usize {
    let total_pixels = width.saturating_mul(height);
    if total_pixels < MIN_PARALLEL_RENDER_PIXELS {
        return 1;
    }

    let max_workers_from_rows = height.div_ceil(MIN_FULL_REDRAW_ROWS_PER_WORKER).max(1);
    thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(MAX_RENDER_WORKERS)
        .min(max_workers_from_rows)
        .max(1)
}

fn full_redraw_task_count(height: usize, worker_count: usize) -> usize {
    if worker_count <= 1 || height <= 1 {
        return 1;
    }

    let desired_tasks = worker_count.saturating_mul(FULL_REDRAW_TASKS_PER_WORKER);
    let max_tasks_from_rows = height.div_ceil(MIN_FULL_REDRAW_ROWS_PER_TASK).max(1);
    desired_tasks.min(max_tasks_from_rows).min(height).max(1)
}

fn duration_to_us(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

#[derive(Clone, Copy)]
struct PreparedBlendColor {
    packed: u32,
    linear: LinearRgba,
}

impl PreparedBlendColor {
    fn new(color: Color) -> Self {
        Self {
            packed: pack_rgb(color),
            linear: color.to_linear_rgba(),
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn blend_pixel(buffer: &mut [u32], width: usize, height: usize, x: i32, y: i32, color: Color) {
    if color.a == 0 {
        return;
    }

    let Some(index) = buffer_pixel_index(width, height, x, y) else {
        return;
    };
    if color.a == 255 {
        buffer[index] = pack_rgb(color);
        set_current_alpha_at(index, u8::MAX);
        return;
    }

    blend_linear_over(buffer, index, color.to_linear_rgba());
}

fn blend_prepared_pixel(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    color: PreparedBlendColor,
) {
    if color.linear.a <= 0.0 {
        return;
    }

    let Some(index) = buffer_pixel_index(width, height, x, y) else {
        return;
    };
    if color.linear.a >= 1.0 {
        buffer[index] = color.packed;
        set_current_alpha_at(index, u8::MAX);
        return;
    }

    blend_linear_over(buffer, index, color.linear);
}

fn blend_prepared_pixel_with_coverage(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    color: PreparedBlendColor,
    base_alpha: u8,
    coverage: u8,
) {
    if coverage == 0 || base_alpha == 0 {
        return;
    }

    if coverage == u8::MAX {
        blend_prepared_pixel(buffer, width, height, x, y, color);
        return;
    }

    let Some(index) = buffer_pixel_index(width, height, x, y) else {
        return;
    };
    blend_prepared_pixel_with_coverage_at_index(buffer, index, color, base_alpha, coverage);
}

fn blend_prepared_pixel_with_coverage_at_index(
    buffer: &mut [u32],
    index: usize,
    color: PreparedBlendColor,
    base_alpha: u8,
    coverage: u8,
) {
    if coverage == 0 || base_alpha == 0 {
        return;
    }
    if coverage == u8::MAX {
        if color.linear.a <= 0.0 {
            return;
        }
        if color.linear.a >= 1.0 {
            buffer[index] = color.packed;
            set_current_alpha_at(index, u8::MAX);
        } else {
            blend_linear_over(buffer, index, color.linear);
        }
        return;
    }

    blend_mask_pixel_scalar(&mut buffer[index], index, coverage, color, base_alpha);
}

fn blend_prepared_pixel_with_coverage_at_index_opaque_target(
    buffer: &mut [u32],
    index: usize,
    color: PreparedBlendColor,
    base_alpha: u8,
    coverage: u8,
) {
    let alpha = if coverage == u8::MAX {
        color.linear.a
    } else {
        f32::from(scale_alpha(coverage, base_alpha)) / 255.0
    };
    if alpha <= 0.0 {
        return;
    }
    if alpha >= 1.0 {
        buffer[index] = color.packed;
        return;
    }

    let destination = unpack_linear_rgb(buffer[index]);
    let inverse_alpha = 1.0 - alpha;
    buffer[index] = pack_linear_rgb(LinearRgba {
        r: color.linear.r * alpha + destination.r * inverse_alpha,
        g: color.linear.g * alpha + destination.g * inverse_alpha,
        b: color.linear.b * alpha + destination.b * inverse_alpha,
        a: 1.0,
    });
}

fn blend_mask_pixel_scalar(
    pixel: &mut u32,
    index: usize,
    coverage: u8,
    color: PreparedBlendColor,
    base_alpha: u8,
) {
    let alpha = scale_alpha(coverage, base_alpha);
    if alpha == 0 {
        return;
    }
    if alpha == u8::MAX {
        *pixel = color.packed;
        set_current_alpha_at(index, u8::MAX);
        return;
    }

    let alpha = alpha as f32 / 255.0;
    let inverse_alpha = 1.0 - alpha;
    let destination = unpack_linear_rgb(*pixel);
    let Some(destination_alpha) = current_alpha_at(index).map(|alpha| f32::from(alpha) / 255.0)
    else {
        *pixel = pack_linear_rgb(LinearRgba {
            r: color.linear.r * alpha + destination.r * inverse_alpha,
            g: color.linear.g * alpha + destination.g * inverse_alpha,
            b: color.linear.b * alpha + destination.b * inverse_alpha,
            a: 1.0,
        });
        return;
    };
    let output_alpha = alpha + destination_alpha * inverse_alpha;
    if output_alpha <= f32::EPSILON {
        *pixel = pack_transparent();
        set_current_alpha_at(index, 0);
        return;
    }

    *pixel = pack_linear_rgb(LinearRgba {
        r: (color.linear.r * alpha + destination.r * destination_alpha * inverse_alpha)
            / output_alpha,
        g: (color.linear.g * alpha + destination.g * destination_alpha * inverse_alpha)
            / output_alpha,
        b: (color.linear.b * alpha + destination.b * destination_alpha * inverse_alpha)
            / output_alpha,
        a: 1.0,
    });
    set_current_alpha_at(index, alpha_to_u8(output_alpha));
}

fn blend_mask_row(
    buffer_row: &mut [u32],
    buffer_start: usize,
    coverages: &[u8],
    color: PreparedBlendColor,
    base_alpha: u8,
) {
    let len = buffer_row.len().min(coverages.len());
    if base_alpha == 0 || len == 0 {
        return;
    }

    let buffer_row = &mut buffer_row[..len];
    let coverages = &coverages[..len];

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("sse2") {
            // SAFETY: The call is gated behind a runtime SSE2 feature check.
            unsafe {
                blend_mask_row_sse2(buffer_row, buffer_start, coverages, color, base_alpha);
            }
            return;
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline ISA.
        unsafe {
            blend_mask_row_neon(buffer_row, buffer_start, coverages, color, base_alpha);
        }
        return;
    }

    #[cfg(target_arch = "arm")]
    {
        if std::arch::is_arm_feature_detected!("neon") {
            // SAFETY: The call is gated behind a runtime NEON feature check.
            unsafe {
                blend_mask_row_neon(buffer_row, buffer_start, coverages, color, base_alpha);
            }
            return;
        }
    }

    #[cfg(not(target_arch = "aarch64"))]
    blend_mask_row_scalar(buffer_row, buffer_start, coverages, color, base_alpha);
}

fn blend_mask_row_scalar(
    buffer_row: &mut [u32],
    buffer_start: usize,
    coverages: &[u8],
    color: PreparedBlendColor,
    base_alpha: u8,
) {
    for (offset, (pixel, &coverage)) in buffer_row.iter_mut().zip(coverages).enumerate() {
        blend_mask_pixel_scalar(pixel, buffer_start + offset, coverage, color, base_alpha);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
unsafe fn blend_mask_row_sse2(
    buffer_row: &mut [u32],
    buffer_start: usize,
    coverages: &[u8],
    color: PreparedBlendColor,
    base_alpha: u8,
) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{_mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_setzero_si128};
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_setzero_si128,
    };

    let mut index = 0;
    let zero = unsafe { _mm_setzero_si128() };
    while index + 16 <= coverages.len() {
        let chunk = unsafe { _mm_loadu_si128(coverages.as_ptr().add(index).cast()) };
        let zero_mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, zero)) };
        if zero_mask == 0xFFFF {
            index += 16;
            continue;
        }

        let chunk_end = index + 16;
        blend_mask_row_scalar(
            &mut buffer_row[index..chunk_end],
            buffer_start + index,
            &coverages[index..chunk_end],
            color,
            base_alpha,
        );
        index = chunk_end;
    }

    if index < coverages.len() {
        blend_mask_row_scalar(
            &mut buffer_row[index..],
            buffer_start + index,
            &coverages[index..],
            color,
            base_alpha,
        );
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn blend_mask_row_neon(
    buffer_row: &mut [u32],
    buffer_start: usize,
    coverages: &[u8],
    color: PreparedBlendColor,
    base_alpha: u8,
) {
    use std::arch::aarch64::{
        vceqq_u8, vdupq_n_u8, vgetq_lane_u64, vld1q_u8, vreinterpretq_u64_u8,
    };

    let mut index = 0;
    let zero = unsafe { vdupq_n_u8(0) };
    while index + 16 <= coverages.len() {
        let chunk = unsafe { vld1q_u8(coverages.as_ptr().add(index)) };
        let zero_mask = unsafe { vreinterpretq_u64_u8(vceqq_u8(chunk, zero)) };
        let low = unsafe { vgetq_lane_u64(zero_mask, 0) };
        let high = unsafe { vgetq_lane_u64(zero_mask, 1) };
        if low == u64::MAX && high == u64::MAX {
            index += 16;
            continue;
        }

        let chunk_end = index + 16;
        blend_mask_row_scalar(
            &mut buffer_row[index..chunk_end],
            buffer_start + index,
            &coverages[index..chunk_end],
            color,
            base_alpha,
        );
        index = chunk_end;
    }

    if index < coverages.len() {
        blend_mask_row_scalar(
            &mut buffer_row[index..],
            buffer_start + index,
            &coverages[index..],
            color,
            base_alpha,
        );
    }
}

#[cfg(target_arch = "arm")]
#[target_feature(enable = "neon")]
unsafe fn blend_mask_row_neon(
    buffer_row: &mut [u32],
    buffer_start: usize,
    coverages: &[u8],
    color: PreparedBlendColor,
    base_alpha: u8,
) {
    use std::arch::arm::{vceqq_u8, vdupq_n_u8, vgetq_lane_u64, vld1q_u8, vreinterpretq_u64_u8};

    let mut index = 0;
    let zero = unsafe { vdupq_n_u8(0) };
    while index + 16 <= coverages.len() {
        let chunk = unsafe { vld1q_u8(coverages.as_ptr().add(index)) };
        let zero_mask = unsafe { vreinterpretq_u64_u8(vceqq_u8(chunk, zero)) };
        let low = unsafe { vgetq_lane_u64(zero_mask, 0) };
        let high = unsafe { vgetq_lane_u64(zero_mask, 1) };
        if low == u64::MAX && high == u64::MAX {
            index += 16;
            continue;
        }

        let chunk_end = index + 16;
        blend_mask_row_scalar(
            &mut buffer_row[index..chunk_end],
            buffer_start + index,
            &coverages[index..chunk_end],
            color,
            base_alpha,
        );
        index = chunk_end;
    }

    if index < coverages.len() {
        blend_mask_row_scalar(
            &mut buffer_row[index..],
            buffer_start + index,
            &coverages[index..],
            color,
            base_alpha,
        );
    }
}

fn buffer_pixel_index(width: usize, height: usize, x: i32, y: i32) -> Option<usize> {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return None;
    }

    let rows = current_render_buffer_rows();
    let y = y as usize;
    if y < rows.start || y >= rows.end {
        return None;
    }

    Some((y - rows.start) * width + x as usize)
}

fn blend_linear_over(buffer: &mut [u32], index: usize, source: LinearRgba) {
    let destination = unpack_linear_rgb(buffer[index]);
    let alpha = source.a;
    let inverse_alpha = 1.0 - alpha;
    let Some(destination_alpha) = current_alpha_at(index).map(|alpha| f32::from(alpha) / 255.0)
    else {
        buffer[index] = pack_linear_rgb(LinearRgba {
            r: source.r * alpha + destination.r * inverse_alpha,
            g: source.g * alpha + destination.g * inverse_alpha,
            b: source.b * alpha + destination.b * inverse_alpha,
            a: 1.0,
        });
        return;
    };
    let output_alpha = alpha + destination_alpha * inverse_alpha;
    if output_alpha <= f32::EPSILON {
        buffer[index] = pack_transparent();
        set_current_alpha_at(index, 0);
        return;
    }

    buffer[index] = pack_linear_rgb(LinearRgba {
        r: (source.r * alpha + destination.r * destination_alpha * inverse_alpha) / output_alpha,
        g: (source.g * alpha + destination.g * destination_alpha * inverse_alpha) / output_alpha,
        b: (source.b * alpha + destination.b * destination_alpha * inverse_alpha) / output_alpha,
        a: output_alpha,
    });
    set_current_alpha_at(index, alpha_to_u8(output_alpha));
}

fn blend_premultiplied_linear_over(buffer: &mut [u32], index: usize, source: LinearRgba) {
    let destination = unpack_linear_rgb(buffer[index]);
    let inverse_alpha = 1.0 - source.a;
    let Some(destination_alpha) = current_alpha_at(index).map(|alpha| f32::from(alpha) / 255.0)
    else {
        buffer[index] = pack_linear_rgb(LinearRgba {
            r: source.r + destination.r * inverse_alpha,
            g: source.g + destination.g * inverse_alpha,
            b: source.b + destination.b * inverse_alpha,
            a: 1.0,
        });
        return;
    };
    let output_alpha = source.a + destination_alpha * inverse_alpha;
    if output_alpha <= f32::EPSILON {
        buffer[index] = pack_transparent();
        set_current_alpha_at(index, 0);
        return;
    }

    buffer[index] = pack_linear_rgb(LinearRgba {
        r: (source.r + destination.r * destination_alpha * inverse_alpha) / output_alpha,
        g: (source.g + destination.g * destination_alpha * inverse_alpha) / output_alpha,
        b: (source.b + destination.b * destination_alpha * inverse_alpha) / output_alpha,
        a: output_alpha,
    });
    set_current_alpha_at(index, alpha_to_u8(output_alpha));
}

fn alpha_to_u8(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn scale_alpha(coverage: u8, alpha: u8) -> u8 {
    if alpha == u8::MAX {
        coverage
    } else {
        ((u16::from(coverage) * u16::from(alpha) + 127) / 255) as u8
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use cssimpler_core::fonts::{
        FontFamily, TextStyle, TextTransform, layout_text_block, register_font_file,
    };
    use cssimpler_core::{
        AnglePercentageValue, BackdropOcclusion, BackgroundLayer, BorderLineStyle, BoxShadow,
        CircleRadius, Color, ConicGradient, CornerRadius, ElementPath, ExtractedScene,
        GradientDirection, GradientHorizontal, GradientInterpolation, GradientPoint, GradientStop,
        GradientVertical, Insets, LayoutBox, LengthPercentageValue, LinearGradient, NativeMaterial,
        Overflow, RadialGradient, RadialShape, RenderNode, ShadowEffect, TextEditDecoration,
        TextSelectionRange, TextSelectionStyle, TextStrokeStyle, Transform2D, TransformMatrix3d,
        TransformOperation, TransformStyleMode, VisualStyle, ZIndex,
    };

    use crate::{
        ClipRect, DirtyRenderJob, FrameInfo, FramePaintMode, FramePaintReason, GlassRenderMode,
        MouseEventKind, ViewportSize, WindowConfig, WorkerPool, blend_pixel,
        build_incremental_render_jobs, coalesce_dirty_regions, coalesce_nearby_dirty_regions,
        deferred_hit_collection_visits, dirty_job_group_rows, dirty_regions_between_scenes,
        dispatch_click, dispatch_hover_transition_events, dispatch_mouse_event,
        distribute_dirty_render_jobs, drawable_viewport_size, full_redraw_task_count,
        hit_test_element_path, incremental_scene_passes_for_full_redraw_heuristic, is_transparent,
        pack_rgb, pack_rgba, render_scene_update, render_scene_update_internal_from_roots,
        render_to_buffer, reset_deferred_hit_collection_visits, resize_buffer,
        scenes_match_visuals, should_full_redraw, should_present_frame, should_present_scene,
        unpack_alpha8, unpack_rgb,
    };

    static CLICK_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CLICK_TARGET: AtomicUsize = AtomicUsize::new(0);
    static EVENT_FLAGS: AtomicUsize = AtomicUsize::new(0);
    const FLAG_PARENT_ENTER: usize = 1 << 0;
    const FLAG_CHILD_ENTER: usize = 1 << 1;
    const FLAG_CHILD_OVER: usize = 1 << 2;
    const FLAG_CHILD_OUT: usize = 1 << 3;
    const FLAG_CHILD_LEAVE: usize = 1 << 4;
    const FLAG_PARENT_LEAVE: usize = 1 << 5;
    const FLAG_MOUSE_MOVE: usize = 1 << 6;
    const FLAG_MOUSE_DOWN: usize = 1 << 7;
    const FLAG_MOUSE_UP: usize = 1 << 8;
    const FLAG_CONTEXT_MENU: usize = 1 << 9;
    const FLAG_DBLCLICK: usize = 1 << 10;

    #[test]
    fn worker_pool_waiting_thread_executes_queued_tasks() {
        let pool = WorkerPool::new(0);
        let completed = AtomicUsize::new(0);

        pool.scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    completed.fetch_add(1, Ordering::Relaxed);
                });
            }
        });

        assert_eq!(completed.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn worker_pool_serializes_concurrent_borrowed_scopes() {
        let pool = WorkerPool::new(2);
        let completed = AtomicUsize::new(0);

        for _ in 0..64 {
            thread::scope(|threads| {
                for _ in 0..2 {
                    let pool = &pool;
                    let completed = &completed;
                    threads.spawn(move || {
                        pool.scope(|scope| {
                            for _ in 0..8 {
                                scope.spawn(|| {
                                    completed.fetch_add(1, Ordering::Relaxed);
                                });
                            }
                        });
                    });
                }
            });
        }

        assert_eq!(completed.load(Ordering::Relaxed), 64 * 16);
    }

    #[test]
    fn full_redraw_uses_multiple_tasks_per_worker() {
        assert_eq!(full_redraw_task_count(1_150, 12), 36);
        assert_eq!(full_redraw_task_count(640, 8), 20);
        assert_eq!(full_redraw_task_count(80, 1), 1);
    }

    #[test]
    fn follow_up_frame_preserves_identity_without_reusing_elapsed_time() {
        let frame = FrameInfo {
            frame_index: 42,
            delta: Duration::from_millis(57),
        };

        assert_eq!(
            frame.follow_up(),
            FrameInfo {
                frame_index: 42,
                delta: Duration::ZERO,
            }
        );
    }

    #[test]
    fn window_config_opts_into_glass_capable_transparency() {
        let config = WindowConfig::new("glass", 320, 180)
            .with_glass_capable(true)
            .with_decorations(false);

        assert!(config.glass_capable);
        assert!(!config.decorations);
    }

    fn promoted_surface_scene(transform: Transform2D, child_color: Color) -> Vec<RenderNode> {
        vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 120.0, 90.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(245, 247, 250)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(24.0, 18.0, 56.0, 40.0))
                        .with_style(VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            corner_radius: CornerRadius::all(10.0),
                            transform,
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(30.0, 24.0, 18.0, 12.0))
                                .with_style(VisualStyle {
                                    background: Some(child_color),
                                    corner_radius: CornerRadius::all(4.0),
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ]
    }

    fn increment_click_count() {
        CLICK_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    fn mark_parent_clicked() {
        CLICK_TARGET.store(1, Ordering::SeqCst);
    }

    fn mark_child_clicked() {
        CLICK_TARGET.store(2, Ordering::SeqCst);
    }

    fn alternate_click_handler() {
        CLICK_COUNT.fetch_add(10, Ordering::SeqCst);
    }

    fn mark_parent_enter() {
        EVENT_FLAGS.fetch_or(FLAG_PARENT_ENTER, Ordering::SeqCst);
    }

    fn mark_child_enter() {
        EVENT_FLAGS.fetch_or(FLAG_CHILD_ENTER, Ordering::SeqCst);
    }

    fn mark_child_over() {
        EVENT_FLAGS.fetch_or(FLAG_CHILD_OVER, Ordering::SeqCst);
    }

    fn mark_child_out() {
        EVENT_FLAGS.fetch_or(FLAG_CHILD_OUT, Ordering::SeqCst);
    }

    fn mark_child_leave() {
        EVENT_FLAGS.fetch_or(FLAG_CHILD_LEAVE, Ordering::SeqCst);
    }

    fn mark_parent_leave() {
        EVENT_FLAGS.fetch_or(FLAG_PARENT_LEAVE, Ordering::SeqCst);
    }

    fn mark_mouse_move() {
        EVENT_FLAGS.fetch_or(FLAG_MOUSE_MOVE, Ordering::SeqCst);
    }

    fn mark_mouse_down() {
        EVENT_FLAGS.fetch_or(FLAG_MOUSE_DOWN, Ordering::SeqCst);
    }

    fn mark_mouse_up() {
        EVENT_FLAGS.fetch_or(FLAG_MOUSE_UP, Ordering::SeqCst);
    }

    fn mark_context_menu() {
        EVENT_FLAGS.fetch_or(FLAG_CONTEXT_MENU, Ordering::SeqCst);
    }

    fn mark_dblclick() {
        EVENT_FLAGS.fetch_or(FLAG_DBLCLICK, Ordering::SeqCst);
    }

    fn bundled_font_family() -> String {
        let asset_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/assets/powerline-demo.ttf");
        let families = register_font_file(&asset_path)
            .expect("bundled powerline demo font should register during renderer tests");
        let family = families
            .into_iter()
            .next()
            .expect("bundled powerline font should expose at least one family name");
        super::fonts::clear_text_mask_cache_for_tests();
        family
    }

    fn text_scene_with_content(style: TextStyle, content: &str) -> Vec<RenderNode> {
        vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 320.0, 120.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(245, 247, 250)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::text(LayoutBox::new(20.0, 28.0, 280.0, 56.0), content).with_style(
                        VisualStyle {
                            foreground: Color::rgb(17, 37, 61),
                            text: style,
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ]
    }

    fn text_scene(style: TextStyle) -> Vec<RenderNode> {
        text_scene_with_content(style, "WWW iii 0123456789")
    }

    #[test]
    fn offscreen_rendering_marks_the_expected_pixels() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(2.0, 3.0, 6.0, 5.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert!(buffer.contains(&pack_rgb(Color::rgb(40, 120, 220))));
    }

    #[test]
    fn positioned_z_index_paints_the_whole_subtree_above_later_siblings() {
        let menu_color = Color::rgb(34, 197, 94);
        let option_color = Color::rgb(37, 99, 235);
        let covered_color = Color::rgb(239, 68, 68);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 40.0))
                .with_style(VisualStyle {
                    background: Some(Color::WHITE),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0))
                        .with_style(VisualStyle {
                            background: Some(menu_color),
                            positioned: true,
                            z_index: ZIndex::Integer(1000),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(8.0, 8.0, 8.0, 8.0)).with_style(
                                VisualStyle {
                                    background: Some(option_color),
                                    ..VisualStyle::default()
                                },
                            ),
                        ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(6.0, 6.0, 24.0, 24.0)).with_style(
                        VisualStyle {
                            background: Some(covered_color),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 40 * 40];

        render_to_buffer(&scene, &mut buffer, 40, 40, Color::WHITE);

        assert_eq!(buffer[5 * 40 + 5], pack_rgb(menu_color));
        assert_eq!(buffer[10 * 40 + 10], pack_rgb(option_color));
    }

    #[test]
    fn nested_positioned_z_index_paints_above_later_uncle_without_lifting_parent() {
        let wrapper_color = Color::rgb(34, 197, 94);
        let menu_color = Color::rgb(37, 99, 235);
        let covered_color = Color::rgb(239, 68, 68);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 40.0))
                .with_style(VisualStyle {
                    background: Some(Color::WHITE),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 32.0))
                        .with_style(VisualStyle {
                            background: Some(wrapper_color),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(8.0, 8.0, 12.0, 12.0)).with_style(
                                VisualStyle {
                                    background: Some(menu_color),
                                    positioned: true,
                                    z_index: ZIndex::Integer(1000),
                                    ..VisualStyle::default()
                                },
                            ),
                        ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0)).with_style(
                        VisualStyle {
                            background: Some(covered_color),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 40 * 40];

        render_to_buffer(&scene, &mut buffer, 40, 40, Color::WHITE);

        assert_eq!(buffer[5 * 40 + 5], pack_rgb(covered_color));
        assert_eq!(buffer[10 * 40 + 10], pack_rgb(menu_color));
    }

    #[test]
    fn nested_positioned_z_index_dropdown_background_covers_later_text_siblings() {
        let dropdown_path = ElementPath::root(0)
            .with_child(0)
            .with_child(0)
            .with_child(0);
        let covered_path = ElementPath::root(0).with_child(1);
        let text_style = TextStyle {
            size_px: 14.0,
            ..TextStyle::default()
        };
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 180.0, 140.0))
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 64.0)).with_child(
                        RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 64.0)).with_child(
                            RenderNode::container(LayoutBox::new(8.0, 28.0, 128.0, 92.0))
                                .with_element_path(dropdown_path.clone())
                                .with_style(VisualStyle {
                                    background: Some(Color::WHITE),
                                    positioned: true,
                                    z_index: ZIndex::Integer(1000),
                                    ..VisualStyle::default()
                                })
                                .with_child(
                                    RenderNode::container(LayoutBox::new(16.0, 78.0, 36.0, 18.0))
                                        .with_style(VisualStyle {
                                            background: Some(Color::rgb(37, 99, 235)),
                                            ..VisualStyle::default()
                                        }),
                                ),
                        ),
                    ),
                )
                .with_child(
                    RenderNode::text(LayoutBox::new(0.0, 44.0, 160.0, 20.0), "Finishers added.")
                        .with_element_path(covered_path.clone())
                        .with_style(VisualStyle {
                            foreground: Color::BLACK,
                            text: text_style.clone(),
                            ..VisualStyle::default()
                        }),
                )
                .with_child(
                    RenderNode::text(LayoutBox::new(0.0, 66.0, 160.0, 20.0), "Discount (%)")
                        .with_style(VisualStyle {
                            foreground: Color::BLACK,
                            text: text_style,
                            ..VisualStyle::default()
                        }),
                ),
        ];
        let mut buffer = vec![0_u32; 180 * 140];

        render_to_buffer(&scene, &mut buffer, 180, 140, Color::WHITE);

        let black = pack_rgb(Color::BLACK);
        let dropdown_text_overlap_has_black = (44..86).any(|y| {
            (8..136).any(|x| {
                let pixel = buffer[y * 180 + x];
                pixel == black || unpack_rgb(pixel) == Color::BLACK
            })
        });
        assert!(
            !dropdown_text_overlap_has_black,
            "later normal-flow text should not paint over the raised dropdown background"
        );
        assert_eq!(
            hit_test_element_path(&scene, 12.0, 50.0),
            Some(dropdown_path),
            "hit testing should prefer the raised dropdown over the later text sibling"
        );
        assert_eq!(
            hit_test_element_path(&scene, 2.0, 50.0),
            Some(covered_path),
            "normal-flow text outside the dropdown should still be reachable"
        );
    }

    #[test]
    fn nested_positioned_z_index_dropdown_covers_later_text_inside_rounded_clip_path() {
        let text_style = TextStyle {
            size_px: 14.0,
            ..TextStyle::default()
        };
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 180.0, 140.0))
                .with_style(VisualStyle {
                    corner_radius: CornerRadius::all(4.0),
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 64.0)).with_child(
                        RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 64.0)).with_child(
                            RenderNode::container(LayoutBox::new(8.0, 28.0, 128.0, 92.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::WHITE),
                                    positioned: true,
                                    z_index: ZIndex::Integer(1000),
                                    ..VisualStyle::default()
                                }),
                        ),
                    ),
                )
                .with_child(
                    RenderNode::text(LayoutBox::new(0.0, 44.0, 160.0, 20.0), "Finishers added.")
                        .with_style(VisualStyle {
                            foreground: Color::BLACK,
                            text: text_style.clone(),
                            ..VisualStyle::default()
                        }),
                )
                .with_child(
                    RenderNode::text(LayoutBox::new(0.0, 66.0, 160.0, 20.0), "Discount (%)")
                        .with_style(VisualStyle {
                            foreground: Color::BLACK,
                            text: text_style,
                            ..VisualStyle::default()
                        }),
                ),
        ];
        let mut buffer = vec![0_u32; 180 * 140];

        render_to_buffer(&scene, &mut buffer, 180, 140, Color::WHITE);

        let black = pack_rgb(Color::BLACK);
        let dropdown_text_overlap_has_black = (44..86).any(|y| {
            (8..136).any(|x| {
                let pixel = buffer[y * 180 + x];
                pixel == black || unpack_rgb(pixel) == Color::BLACK
            })
        });
        assert!(
            !dropdown_text_overlap_has_black,
            "later text should not paint over a raised dropdown on the rounded clip path"
        );
    }

    #[test]
    fn incremental_opening_nested_z_index_dropdown_matches_full_render() {
        fn scene(dropdown_open: bool) -> Vec<RenderNode> {
            let text_style = TextStyle {
                size_px: 14.0,
                ..TextStyle::default()
            };
            let mut size_control = RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 64.0));
            if dropdown_open {
                size_control = size_control.with_child(
                    RenderNode::container(LayoutBox::new(8.0, 28.0, 128.0, 92.0)).with_style(
                        VisualStyle {
                            background: Some(Color::WHITE),
                            positioned: true,
                            z_index: ZIndex::Integer(1000),
                            ..VisualStyle::default()
                        },
                    ),
                );
            }

            vec![
                RenderNode::container(LayoutBox::new(0.0, 0.0, 180.0, 140.0))
                    .with_child(
                        RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 64.0))
                            .with_child(size_control),
                    )
                    .with_child(
                        RenderNode::text(
                            LayoutBox::new(0.0, 44.0, 160.0, 20.0),
                            "Finishers added.",
                        )
                        .with_style(VisualStyle {
                            foreground: Color::BLACK,
                            text: text_style.clone(),
                            ..VisualStyle::default()
                        }),
                    )
                    .with_child(
                        RenderNode::text(LayoutBox::new(0.0, 66.0, 160.0, 20.0), "Discount (%)")
                            .with_style(VisualStyle {
                                foreground: Color::BLACK,
                                text: text_style,
                                ..VisualStyle::default()
                            }),
                    ),
            ]
        }

        let previous = scene(false);
        let next = scene(true);
        let mut incremental = vec![0_u32; 180 * 140];
        let mut full = vec![0_u32; 180 * 140];

        render_to_buffer(&previous, &mut incremental, 180, 140, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 180, 140, Color::WHITE);
        render_to_buffer(&next, &mut full, 180, 140, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn non_positioned_z_index_does_not_reorder_siblings() {
        let early_color = Color::rgb(34, 197, 94);
        let later_color = Color::rgb(239, 68, 68);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 24.0, 24.0))
                .with_child(
                    RenderNode::container(LayoutBox::new(2.0, 2.0, 16.0, 16.0)).with_style(
                        VisualStyle {
                            background: Some(early_color),
                            z_index: ZIndex::Integer(1000),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 16.0, 16.0)).with_style(
                        VisualStyle {
                            background: Some(later_color),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 24 * 24];

        render_to_buffer(&scene, &mut buffer, 24, 24, Color::WHITE);

        assert_eq!(buffer[8 * 24 + 8], pack_rgb(later_color));
    }

    #[test]
    fn hit_testing_uses_positioned_z_index_order() {
        let root_path = ElementPath::root(0);
        let menu_path = root_path.with_child(0);
        let option_path = menu_path.with_child(0);
        let covered_path = root_path.with_child(1);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 40.0))
                .with_element_path(root_path)
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0))
                        .with_element_path(menu_path)
                        .with_style(VisualStyle {
                            positioned: true,
                            z_index: ZIndex::Integer(1000),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(8.0, 8.0, 8.0, 8.0))
                                .with_element_path(option_path.clone()),
                        ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(6.0, 6.0, 24.0, 24.0))
                        .with_element_path(covered_path),
                ),
        ];

        let hit = hit_test_element_path(&scene, 10.0, 10.0);

        assert_eq!(hit, Some(option_path));
    }

    #[test]
    fn hit_testing_promotes_nested_positioned_z_index_without_lifting_parent() {
        let root_path = ElementPath::root(0);
        let wrapper_path = root_path.with_child(0);
        let menu_path = wrapper_path.with_child(0);
        let covered_path = root_path.with_child(1);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 40.0))
                .with_element_path(root_path)
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 32.0))
                        .with_element_path(wrapper_path)
                        .with_child(
                            RenderNode::container(LayoutBox::new(8.0, 8.0, 12.0, 12.0))
                                .with_element_path(menu_path.clone())
                                .with_style(VisualStyle {
                                    positioned: true,
                                    z_index: ZIndex::Integer(1000),
                                    ..VisualStyle::default()
                                }),
                        ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0))
                        .with_element_path(covered_path.clone()),
                ),
        ];

        assert_eq!(hit_test_element_path(&scene, 10.0, 10.0), Some(menu_path));
        assert_eq!(hit_test_element_path(&scene, 5.0, 5.0), Some(covered_path));
    }

    #[test]
    fn event_hit_testing_promotes_nested_positioned_z_index() {
        CLICK_TARGET.store(0, Ordering::SeqCst);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 40.0))
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 32.0)).with_child(
                        RenderNode::container(LayoutBox::new(8.0, 8.0, 12.0, 12.0))
                            .with_style(VisualStyle {
                                positioned: true,
                                z_index: ZIndex::Integer(1000),
                                ..VisualStyle::default()
                            })
                            .on_click(mark_child_clicked),
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0))
                        .on_click(mark_parent_clicked),
                ),
        ];

        assert!(dispatch_click(&scene, 10.0, 10.0));
        assert_eq!(CLICK_TARGET.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn hit_testing_keeps_negative_z_index_behind_normal_content() {
        CLICK_TARGET.store(0, Ordering::SeqCst);
        let negative_path = ElementPath::root(0).with_child(0);
        let normal_path = ElementPath::root(0).with_child(1);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 40.0))
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0))
                        .with_element_path(negative_path)
                        .with_style(VisualStyle {
                            positioned: true,
                            z_index: ZIndex::Integer(-1),
                            ..VisualStyle::default()
                        })
                        .on_click(mark_child_clicked),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(4.0, 4.0, 24.0, 24.0))
                        .with_element_path(normal_path.clone())
                        .on_click(mark_parent_clicked),
                ),
        ];

        assert_eq!(hit_test_element_path(&scene, 10.0, 10.0), Some(normal_path));
        assert!(dispatch_click(&scene, 10.0, 10.0));
        assert_eq!(CLICK_TARGET.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn axis_aligned_hit_collection_visits_deep_nodes_once_per_context() {
        const DEPTH: usize = 192;

        let deepest_path = ElementPath {
            root: 0,
            children: vec![0; DEPTH - 1],
        };
        let mut root = RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 32.0))
            .with_element_path(deepest_path.clone())
            .on_click(mark_child_clicked);
        for level in (0..DEPTH - 1).rev() {
            root = RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 32.0))
                .with_element_path(ElementPath {
                    root: 0,
                    children: vec![0; level],
                })
                .with_child(root);
        }
        let scene = vec![root];

        reset_deferred_hit_collection_visits();
        assert_eq!(hit_test_element_path(&scene, 8.0, 8.0), Some(deepest_path));
        assert_eq!(deferred_hit_collection_visits(), DEPTH);

        CLICK_TARGET.store(0, Ordering::SeqCst);
        reset_deferred_hit_collection_visits();
        assert!(dispatch_click(&scene, 8.0, 8.0));
        assert_eq!(CLICK_TARGET.load(Ordering::SeqCst), 2);
        assert_eq!(deferred_hit_collection_visits(), DEPTH);
    }

    #[test]
    fn multithreaded_full_redraw_matches_the_single_threaded_result() {
        let _shadow_cache_guard = super::shadow::lock_shadow_mask_cache_for_tests();
        let scene = vec![
            RenderNode::container(LayoutBox::new(8.0, 8.0, 96.0, 72.0))
                .with_style(VisualStyle {
                    background_layers: vec![BackgroundLayer::LinearGradient(LinearGradient {
                        direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgb(14, 165, 233),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgb(244, 114, 182),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    })],
                    shadows: vec![BoxShadow {
                        color: Color::rgba(15, 23, 42, 120),
                        offset_x: 6.0,
                        offset_y: 8.0,
                        blur_radius: 12.0,
                        spread: 2.0,
                    }],
                    corner_radius: CornerRadius::all(16.0),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(20.0, 20.0, 40.0, 24.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgba(255, 255, 255, 180)),
                            filter_drop_shadows: vec![ShadowEffect {
                                color: Some(Color::rgba(56, 189, 248, 110)),
                                offset_x: 0.0,
                                offset_y: 0.0,
                                blur_radius: 8.0,
                                spread: 0.0,
                            }],
                            corner_radius: CornerRadius::all(12.0),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut single = vec![0_u32; 128 * 96];
        let mut threaded = vec![0_u32; 128 * 96];
        let cached_bounds = super::cache_scene_subtree_bounds(&scene);

        super::render_to_buffer_serial(
            &scene,
            &cached_bounds.roots,
            &mut single,
            128,
            96,
            Color::BLACK,
            GlassRenderMode::Fallback,
            None,
        );
        super::render_to_buffer_parallel(
            &scene,
            &cached_bounds,
            &mut threaded,
            128,
            96,
            Color::BLACK,
            4,
            GlassRenderMode::Fallback,
            None,
        );

        assert_eq!(single, threaded);
    }

    #[test]
    fn multithreaded_alpha_full_redraw_matches_the_single_threaded_result() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 96.0, 72.0)).with_style(VisualStyle {
                background: Some(Color::rgb(20, 28, 40)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(8.0, 8.0, 64.0, 42.0))
                .with_style(VisualStyle {
                    native_material: NativeMaterial::Glass,
                    glass_tint: Some(Color::rgba(255, 255, 255, 96)),
                    corner_radius: CornerRadius::all(10.0),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(18.0, 16.0, 30.0, 18.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgba(40, 120, 220, 192)),
                            corner_radius: CornerRadius::all(6.0),
                            ..VisualStyle::default()
                        },
                    ),
                ),
            RenderNode::container(LayoutBox::new(42.0, 30.0, 28.0, 18.0)).with_style(VisualStyle {
                backdrop_occlusion: BackdropOcclusion::Scene,
                corner_radius: CornerRadius::all(5.0),
                ..VisualStyle::default()
            }),
        ];
        let mut single = vec![0_u32; 96 * 72];
        let mut threaded = vec![0_u32; 96 * 72];
        let mut single_alpha = vec![0_u8; 96 * 72];
        let mut threaded_alpha = vec![0_u8; 96 * 72];
        let cached_bounds = super::cache_scene_subtree_bounds(&scene);

        super::render_to_buffer_serial(
            &scene,
            &cached_bounds.roots,
            &mut single,
            96,
            72,
            Color::BLACK,
            GlassRenderMode::NativeWithTint,
            Some(&mut single_alpha),
        );
        super::render_to_buffer_parallel(
            &scene,
            &cached_bounds,
            &mut threaded,
            96,
            72,
            Color::BLACK,
            4,
            GlassRenderMode::NativeWithTint,
            Some(&mut threaded_alpha),
        );

        assert_eq!(single, threaded);
        assert_eq!(single_alpha, threaded_alpha);
    }

    #[test]
    fn multithreaded_alpha_full_redraw_matches_across_odd_band_seams() {
        let _cache_guard = crate::gradient::lock_gradient_cache_for_tests();
        let width = 173_usize;
        let height = 103_usize;
        let worker_count = 6_usize;
        let rows_per_worker = height.div_ceil(worker_count);
        let glass_alpha = 104;
        let mut scene = vec![
            RenderNode::container(LayoutBox::new(0.35, 0.4, 172.1, 102.2)).with_style(
                VisualStyle {
                    background_layers: vec![BackgroundLayer::LinearGradient(LinearGradient {
                        direction: GradientDirection::Angle(127.0),
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgba(14, 165, 233, 224),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgba(168, 85, 247, 192),
                                position: LengthPercentageValue::from_fraction(0.48),
                            },
                            GradientStop {
                                color: Color::rgba(244, 63, 94, 232),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    })],
                    corner_radius: CornerRadius::all(15.25),
                    ..VisualStyle::default()
                },
            ),
            RenderNode::container(LayoutBox::new(4.25, 0.65, 29.5, 101.7)).with_style(
                VisualStyle {
                    native_material: NativeMaterial::Glass,
                    glass_tint: Some(Color::rgba(238, 246, 255, glass_alpha)),
                    corner_radius: CornerRadius::all(8.75),
                    ..VisualStyle::default()
                },
            ),
        ];

        let seam_rows = (rows_per_worker..height)
            .step_by(rows_per_worker)
            .collect::<Vec<_>>();
        for (index, seam_y) in seam_rows.iter().copied().enumerate() {
            scene.push(
                RenderNode::container(LayoutBox::new(
                    42.2 + index as f32 * 24.5,
                    seam_y as f32 - 10.75,
                    23.6,
                    21.5,
                ))
                .with_style(VisualStyle {
                    background: Some(Color::rgba(
                        224 - index as u8 * 18,
                        76 + index as u8 * 21,
                        112 + index as u8 * 17,
                        176 + index as u8 * 12,
                    )),
                    corner_radius: CornerRadius::all(10.75),
                    ..VisualStyle::default()
                }),
            );
        }

        let cached_bounds = super::cache_scene_subtree_bounds(&scene);
        let mut single = vec![0_u32; width * height];
        let mut threaded = vec![0_u32; width * height];
        let mut single_alpha = vec![0_u8; width * height];
        let mut threaded_alpha = vec![0_u8; width * height];

        super::render_to_buffer_serial(
            &scene,
            &cached_bounds.roots,
            &mut single,
            width,
            height,
            Color::rgb(7, 11, 19),
            GlassRenderMode::NativeWithTint,
            Some(&mut single_alpha),
        );
        super::render_to_buffer_parallel(
            &scene,
            &cached_bounds,
            &mut threaded,
            width,
            height,
            Color::rgb(7, 11, 19),
            worker_count,
            GlassRenderMode::NativeWithTint,
            Some(&mut threaded_alpha),
        );

        assert_eq!(single, threaded);
        assert_eq!(single_alpha, threaded_alpha);
        assert_eq!(seam_rows.len(), worker_count - 1);
        for seam_y in seam_rows {
            assert_eq!(threaded_alpha[seam_y * width + 15], glass_alpha);
        }
    }

    #[test]
    fn multithreaded_full_redraw_handles_uneven_last_band_without_copying() {
        let width = 641;
        let height = 481;
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, width as f32, height as f32))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(18, 32, 56)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(11.0, 403.0, 607.0, 71.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgba(220, 72, 48, 176)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let cached_bounds = super::cache_scene_subtree_bounds(&scene);
        let mut single = vec![0_u32; width * height];
        let mut threaded = vec![0_u32; width * height];

        super::render_to_buffer_serial(
            &scene,
            &cached_bounds.roots,
            &mut single,
            width,
            height,
            Color::BLACK,
            GlassRenderMode::Fallback,
            None,
        );
        super::render_to_buffer_parallel(
            &scene,
            &cached_bounds,
            &mut threaded,
            width,
            height,
            Color::BLACK,
            6,
            GlassRenderMode::Fallback,
            None,
        );

        assert_eq!(single, threaded);
    }

    #[test]
    fn identical_box_shadow_masks_are_reused_across_integer_position_changes() {
        let _cache_guard = super::shadow::lock_shadow_mask_cache_for_tests();
        super::clear_shadow_mask_cache_for_tests();
        let shadow = BoxShadow {
            color: Color::rgba(15, 23, 42, 120),
            offset_x: 6.0,
            offset_y: 8.0,
            blur_radius: 12.0,
            spread: 2.0,
        };
        let radius = CornerRadius::all(16.0);
        let first_layout = super::offset_layout(
            super::expand_layout(LayoutBox::new(10.25, 20.0, 96.0, 72.0), shadow.spread),
            shadow.offset_x,
            shadow.offset_y,
        );
        let second_layout = super::offset_layout(
            super::expand_layout(LayoutBox::new(74.25, 52.0, 96.0, 72.0), shadow.spread),
            shadow.offset_x,
            shadow.offset_y,
        );
        let shadow_radius = super::expand_corner_radius(
            LayoutBox::new(10.25, 20.0, 96.0, 72.0),
            radius,
            shadow.spread,
        );

        let (first, _, _) =
            super::cached_shadow_mask(first_layout, shadow_radius, shadow.blur_radius);
        let (second, _, _) =
            super::cached_shadow_mask(second_layout, shadow_radius, shadow.blur_radius);

        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn blend_pixel_respects_local_worker_row_offsets() {
        let mut buffer = vec![0_u32; 3 * 2];

        super::with_render_buffer_rows(super::BufferRows::new(4, 6), || {
            blend_pixel(&mut buffer, 3, 8, 1, 4, Color::rgb(40, 120, 220));
            blend_pixel(&mut buffer, 3, 8, 2, 5, Color::rgb(220, 38, 38));
        });

        assert_eq!(buffer[1], pack_rgb(Color::rgb(40, 120, 220)));
        assert_eq!(buffer[5], pack_rgb(Color::rgb(220, 38, 38)));
    }

    #[test]
    fn image_draw_respects_local_worker_row_offsets() {
        let source = "test-worker-band-image";
        let rgba = [255, 0, 0, 255];
        cssimpler_core::images::register_image(source.into(), 1, 1, &rgba);

        let mut style = cssimpler_core::images::RasterBackground::default();
        style.source = Some(source.into());
        let layout = LayoutBox::new(0.0, 4.0, 3.0, 2.0);
        let mut buffer = vec![0_u32; 3 * 2];

        super::with_render_buffer_rows(super::BufferRows::new(4, 6), || {
            super::image::draw(
                &mut buffer,
                3,
                8,
                layout,
                CornerRadius::ZERO,
                &style,
                super::transform::AffineTransform::IDENTITY,
                &super::transform::ClipState::new(ClipRect::full(3.0, 8.0)),
            );
        });

        assert_ne!(buffer[1], 0);
    }

    #[test]
    fn blend_mask_row_matches_scalar_reference() {
        let mut accelerated = vec![
            pack_rgb(Color::rgb(15, 23, 42)),
            pack_rgb(Color::rgb(226, 232, 240)),
            pack_rgb(Color::rgb(30, 41, 59)),
            pack_rgb(Color::rgb(148, 163, 184)),
            pack_rgb(Color::rgb(8, 47, 73)),
            pack_rgb(Color::rgb(125, 211, 252)),
            pack_rgb(Color::rgb(15, 118, 110)),
            pack_rgb(Color::rgb(244, 114, 182)),
            pack_rgb(Color::rgb(24, 24, 27)),
            pack_rgb(Color::rgb(244, 244, 245)),
            pack_rgb(Color::rgb(76, 29, 149)),
            pack_rgb(Color::rgb(251, 191, 36)),
            pack_rgb(Color::rgb(63, 63, 70)),
            pack_rgb(Color::rgb(214, 211, 209)),
            pack_rgb(Color::rgb(17, 24, 39)),
            pack_rgb(Color::rgb(187, 247, 208)),
            pack_rgb(Color::rgb(67, 56, 202)),
            pack_rgb(Color::rgb(254, 215, 170)),
            pack_rgb(Color::rgb(2, 6, 23)),
        ];
        let mut expected = accelerated.clone();
        let coverages = [
            0, 0, 8, 0, 24, 96, 0, 160, 0, 255, 0, 64, 0, 0, 192, 0, 32, 0, 255,
        ];
        let color = super::PreparedBlendColor::new(Color::rgba(56, 189, 248, 212));

        super::blend_mask_row_scalar(&mut expected, 0, &coverages, color, 180);
        super::blend_mask_row(&mut accelerated, 0, &coverages, color, 180);

        assert_eq!(accelerated, expected);
    }

    #[test]
    fn rounded_background_respects_corner_radius() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(2.0, 2.0, 8.0, 8.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                corner_radius: CornerRadius::all(4.0),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 16 * 16];

        render_to_buffer(&scene, &mut buffer, 16, 16, Color::WHITE);

        assert_eq!(buffer[2 * 16 + 2], pack_rgb(Color::WHITE));
        assert_eq!(buffer[6 * 16 + 6], pack_rgb(Color::rgb(40, 120, 220)));
    }

    #[test]
    fn glass_region_uses_tinted_fallback_without_native_backdrop() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::rgb(20, 28, 40)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(2.0, 2.0, 8.0, 10.0)).with_style(VisualStyle {
                native_material: NativeMaterial::Glass,
                glass_tint: Some(Color::rgba(255, 255, 255, 96)),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 16 * 16];

        render_to_buffer(&scene, &mut buffer, 16, 16, Color::BLACK);

        assert!(!is_transparent(buffer[6 * 16 + 6]));
        assert_ne!(buffer[6 * 16 + 6], pack_rgb(Color::rgb(20, 28, 40)));
        assert_eq!(buffer[1], pack_rgb(Color::rgb(20, 28, 40)));
    }

    #[test]
    fn native_glass_region_clears_to_transparent() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::rgb(20, 28, 40)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(2.0, 2.0, 8.0, 10.0)).with_style(VisualStyle {
                native_material: NativeMaterial::Glass,
                glass_tint: Some(Color::rgba(255, 255, 255, 96)),
                ..VisualStyle::default()
            }),
        ];
        let extracted = ExtractedScene::from_render_roots(&scene);
        let mut buffer = vec![0_u32; 16 * 16];

        let _ = super::render_to_buffer_internal(
            &extracted,
            &mut buffer,
            16,
            16,
            Color::BLACK,
            GlassRenderMode::Native,
        );

        assert!(is_transparent(buffer[6 * 16 + 6]));
        assert_eq!(buffer[1], pack_rgb(Color::rgb(20, 28, 40)));
    }

    #[test]
    fn alpha_presenter_native_glass_region_keeps_tint_alpha() {
        let tint = Color::rgba(255, 255, 255, 128);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::rgb(20, 28, 40)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(2.0, 2.0, 8.0, 10.0)).with_style(VisualStyle {
                native_material: NativeMaterial::Glass,
                glass_tint: Some(tint),
                ..VisualStyle::default()
            }),
        ];
        let extracted = ExtractedScene::from_render_roots(&scene);
        let mut buffer = vec![0_u32; 16 * 16];

        let _ = super::render_to_buffer_internal(
            &extracted,
            &mut buffer,
            16,
            16,
            Color::BLACK,
            GlassRenderMode::NativeWithTint,
        );

        let glass_pixel = buffer[6 * 16 + 6];
        assert_eq!(glass_pixel, pack_rgba(tint));
        assert!(!is_transparent(glass_pixel));
        assert!(unpack_alpha8(glass_pixel) < 255);
        assert_eq!(buffer[1], pack_rgb(Color::rgb(20, 28, 40)));
    }

    #[test]
    fn alpha_buffer_keeps_native_glass_tint_alpha_at_eight_bits() {
        let tint = Color::rgba(255, 255, 255, 17);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::rgb(20, 28, 40)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(2.0, 2.0, 8.0, 10.0)).with_style(VisualStyle {
                native_material: NativeMaterial::Glass,
                glass_tint: Some(tint),
                ..VisualStyle::default()
            }),
        ];
        let extracted = ExtractedScene::from_render_roots(&scene);
        let mut buffer = vec![0_u32; 16 * 16];
        let mut alpha = vec![u8::MAX; 16 * 16];

        let _ = super::render_to_buffer_internal_with_alpha(
            &extracted,
            &mut buffer,
            16,
            16,
            Color::BLACK,
            GlassRenderMode::NativeWithTint,
            Some(&mut alpha),
        );

        let glass_index = 6 * 16 + 6;
        assert_eq!(alpha[glass_index], tint.a);
        assert_eq!(unpack_rgb(buffer[glass_index]), Color::rgb(255, 255, 255));
        assert_eq!(unpack_alpha8(buffer[glass_index]), 0);
        assert_eq!(alpha[1], u8::MAX);
    }

    #[test]
    fn fallback_glass_regions_keep_distinct_region_tints() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 28.0, 14.0)).with_style(VisualStyle {
                background: Some(Color::rgb(20, 28, 40)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(2.0, 2.0, 8.0, 8.0)).with_style(VisualStyle {
                native_material: NativeMaterial::Glass,
                glass_tint: Some(Color::rgba(255, 255, 255, 96)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(14.0, 2.0, 8.0, 8.0)).with_style(VisualStyle {
                native_material: NativeMaterial::Glass,
                glass_tint: Some(Color::rgba(24, 120, 220, 128)),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 28 * 14];

        render_to_buffer(&scene, &mut buffer, 28, 14, Color::BLACK);

        let left_tint = buffer[6 * 28 + 6];
        let right_tint = buffer[6 * 28 + 18];
        assert_ne!(left_tint, pack_rgb(Color::rgb(20, 28, 40)));
        assert_ne!(right_tint, pack_rgb(Color::rgb(20, 28, 40)));
        assert_ne!(left_tint, right_tint);
    }

    #[test]
    fn rounded_gradient_background_emits_partial_edge_pixels() {
        let layout = LayoutBox::new(2.0, 2.0, 8.0, 8.0);
        let radius = CornerRadius::all(4.0);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::WHITE),
                ..VisualStyle::default()
            }),
            RenderNode::container(layout).with_style(VisualStyle {
                corner_radius: radius,
                background_layers: vec![BackgroundLayer::LinearGradient(LinearGradient {
                    direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                    interpolation: GradientInterpolation::LinearSrgb,
                    repeating: false,
                    stops: vec![
                        GradientStop {
                            color: Color::BLACK,
                            position: LengthPercentageValue::from_fraction(0.0),
                        },
                        GradientStop {
                            color: Color::BLACK,
                            position: LengthPercentageValue::from_fraction(1.0),
                        },
                    ],
                })],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 16 * 16];

        render_to_buffer(&scene, &mut buffer, 16, 16, Color::WHITE);

        let white = pack_rgb(Color::WHITE);
        let black = pack_rgb(Color::BLACK);
        let clip = ClipRect::full(16.0, 16.0);
        let mut observed_partial_edge = false;
        for y in 0..16 {
            for x in 0..16 {
                let coverage = super::shapes::rounded_rect_coverage(layout, radius, clip, x, y);
                if coverage == 0 || coverage == u8::MAX {
                    continue;
                }

                let pixel = buffer[y as usize * 16 + x as usize];
                assert_ne!(pixel, white);
                assert_ne!(pixel, black);
                observed_partial_edge = true;
            }
        }

        assert!(
            observed_partial_edge,
            "rounded gradient rendering should produce at least one partially covered edge pixel"
        );
    }

    #[test]
    fn rounded_border_background_seam_does_not_leak_clear_color() {
        let layout = LayoutBox::new(2.25, 2.25, 10.0, 10.0);
        let radius = CornerRadius::all(4.0);
        let border_widths = Insets::all(1.0);
        let background = Color::rgb(40, 70, 100);
        let border = Color::rgb(10, 20, 30);
        let scene = vec![RenderNode::container(layout).with_style(VisualStyle {
            background: Some(background),
            border: cssimpler_core::BorderStyle {
                color: border,
                widths: border_widths,
                line_style: BorderLineStyle::Solid,
            },
            corner_radius: radius,
            ..VisualStyle::default()
        })];
        let mut buffer = vec![0_u32; 16 * 16];

        render_to_buffer(&scene, &mut buffer, 16, 16, Color::WHITE);

        let clip = ClipRect::full(16.0, 16.0);
        let inner_layout = super::shapes::inset_layout(layout, border_widths);
        let inner_radius = super::shapes::inset_corner_radius(layout, radius, border_widths);
        let mut checked_seam_pixels = 0;

        for y in 0_usize..16 {
            for x in 0_usize..16 {
                let x_i32 = x as i32;
                let y_i32 = y as i32;
                let outer_coverage =
                    super::shapes::rounded_rect_coverage(layout, radius, clip, x_i32, y_i32);
                if outer_coverage != u8::MAX {
                    continue;
                }

                let border_coverage = super::shapes::rounded_ring_coverage(
                    layout,
                    radius,
                    Some((inner_layout, inner_radius)),
                    clip,
                    x_i32,
                    y_i32,
                );
                let fill_coverage = super::shapes::rounded_rect_coverage(
                    inner_layout,
                    inner_radius,
                    clip,
                    x_i32,
                    y_i32,
                );
                if border_coverage == 0
                    || border_coverage == u8::MAX
                    || fill_coverage == 0
                    || fill_coverage == u8::MAX
                {
                    continue;
                }

                checked_seam_pixels += 1;
                let pixel = unpack_rgb(buffer[y * 16 + x]);
                assert!(
                    pixel.r <= background.r.max(border.r) + 1
                        && pixel.g <= background.g.max(border.g) + 1
                        && pixel.b <= background.b.max(border.b) + 1,
                    "clear color leaked into rounded border/background seam at ({x}, {y}): {pixel:?}"
                );
            }
        }

        assert!(
            checked_seam_pixels > 0,
            "test fixture should include partially covered border/background seam pixels"
        );
    }

    #[test]
    fn opaque_rect_fast_path_matches_fractional_center_coverage() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.75, 0.25, 2.0, 2.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 4 * 4];

        render_to_buffer(&scene, &mut buffer, 4, 4, Color::WHITE);

        let accent = pack_rgb(Color::rgb(40, 120, 220));
        let white = pack_rgb(Color::WHITE);
        assert_eq!(
            buffer,
            vec![
                white, accent, accent, white, //
                white, accent, accent, white, //
                white, white, white, white, //
                white, white, white, white,
            ]
        );
    }

    #[test]
    fn opaque_rect_fast_path_respects_fractional_overflow_clip_edges() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(1.8, 0.0, 2.0, 2.0))
                .with_style(VisualStyle {
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 4.0, 2.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 5 * 2];

        render_to_buffer(&scene, &mut buffer, 5, 2, Color::WHITE);

        let accent = pack_rgb(Color::rgb(40, 120, 220));
        let white = pack_rgb(Color::WHITE);
        assert_eq!(
            buffer,
            vec![
                white, accent, accent, accent, white, //
                white, accent, accent, accent, white,
            ]
        );
    }

    #[test]
    fn opaque_rectangular_border_fast_path_matches_expected_ring() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(1.25, 1.25, 4.0, 4.0)).with_style(VisualStyle {
                border: cssimpler_core::BorderStyle {
                    color: Color::rgb(15, 23, 42),
                    widths: Insets::all(1.0),
                    line_style: BorderLineStyle::Solid,
                },
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 7 * 7];

        render_to_buffer(&scene, &mut buffer, 7, 7, Color::WHITE);

        let border = pack_rgb(Color::rgb(15, 23, 42));
        let white = pack_rgb(Color::WHITE);
        assert_eq!(
            buffer,
            vec![
                white, white, white, white, white, white, white, //
                white, border, border, border, border, white, white, //
                white, border, white, white, border, white, white, //
                white, border, white, white, border, white, white, //
                white, border, border, border, border, white, white, //
                white, white, white, white, white, white, white, //
                white, white, white, white, white, white, white,
            ]
        );
    }

    #[test]
    fn dashed_rectangular_border_leaves_visible_gaps() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(1.25, 1.25, 4.0, 4.0)).with_style(VisualStyle {
                border: cssimpler_core::BorderStyle {
                    color: Color::rgb(15, 23, 42),
                    widths: Insets::all(1.0),
                    line_style: BorderLineStyle::Dashed,
                },
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 7 * 7];

        render_to_buffer(&scene, &mut buffer, 7, 7, Color::WHITE);

        let border = pack_rgb(Color::rgb(15, 23, 42));
        let white = pack_rgb(Color::WHITE);
        let top_edge = &buffer[7 + 1..7 + 5];
        assert!(
            top_edge.contains(&border),
            "dashed borders should still draw border segments"
        );
        assert!(
            top_edge.contains(&white),
            "dashed borders should introduce gaps on straight edges"
        );
    }

    #[test]
    fn opaque_border_fast_path_respects_fractional_overflow_clip_edges() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(1.8, 0.0, 2.0, 4.0))
                .with_style(VisualStyle {
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 4.0, 4.0)).with_style(
                        VisualStyle {
                            border: cssimpler_core::BorderStyle {
                                color: Color::rgb(15, 23, 42),
                                widths: Insets::all(1.0),
                                line_style: BorderLineStyle::Solid,
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 5 * 4];

        render_to_buffer(&scene, &mut buffer, 5, 4, Color::WHITE);

        let border = pack_rgb(Color::rgb(15, 23, 42));
        let white = pack_rgb(Color::WHITE);
        assert_eq!(
            buffer,
            vec![
                white, border, border, border, white, //
                white, white, white, border, white, //
                white, white, white, border, white, //
                white, border, border, border, white,
            ]
        );
    }

    #[test]
    fn linear_gradients_interpolate_in_oklab_by_default() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 3.0, 1.0)).with_style(VisualStyle {
                background_layers: vec![BackgroundLayer::LinearGradient(LinearGradient {
                    direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                    interpolation: GradientInterpolation::Oklab,
                    repeating: false,
                    stops: vec![
                        GradientStop {
                            color: Color::BLACK,
                            position: LengthPercentageValue::from_fraction(0.0),
                        },
                        GradientStop {
                            color: Color::WHITE,
                            position: LengthPercentageValue::from_fraction(1.0),
                        },
                    ],
                })],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 3];

        render_to_buffer(&scene, &mut buffer, 3, 1, Color::BLACK);

        assert_eq!(unpack_rgb(buffer[1]), Color::rgb(99, 99, 99));
    }

    #[test]
    fn linear_gradients_can_still_interpolate_in_linear_color_space() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 3.0, 1.0)).with_style(VisualStyle {
                background_layers: vec![BackgroundLayer::LinearGradient(LinearGradient {
                    direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                    interpolation: GradientInterpolation::LinearSrgb,
                    repeating: false,
                    stops: vec![
                        GradientStop {
                            color: Color::BLACK,
                            position: LengthPercentageValue::from_fraction(0.0),
                        },
                        GradientStop {
                            color: Color::WHITE,
                            position: LengthPercentageValue::from_fraction(1.0),
                        },
                    ],
                })],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 3];

        render_to_buffer(&scene, &mut buffer, 3, 1, Color::BLACK);

        assert_eq!(unpack_rgb(buffer[1]), Color::rgb(187, 187, 187));
    }

    #[test]
    fn layered_backgrounds_draw_the_first_layer_on_top() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 3.0, 1.0)).with_style(VisualStyle {
                background_layers: vec![
                    BackgroundLayer::LinearGradient(LinearGradient {
                        direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgb(220, 38, 38),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgb(220, 38, 38),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    }),
                    BackgroundLayer::LinearGradient(LinearGradient {
                        direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgb(37, 99, 235),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgb(37, 99, 235),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    }),
                ],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 3];

        render_to_buffer(&scene, &mut buffer, 3, 1, Color::BLACK);

        assert_eq!(buffer[1], pack_rgb(Color::rgb(220, 38, 38)));
    }

    #[test]
    fn linear_gradients_support_length_based_stop_positions() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 5.0, 1.0)).with_style(VisualStyle {
                background_layers: vec![BackgroundLayer::LinearGradient(LinearGradient {
                    direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                    interpolation: GradientInterpolation::Oklab,
                    repeating: false,
                    stops: vec![
                        GradientStop {
                            color: Color::BLACK,
                            position: LengthPercentageValue::from_px(0.0),
                        },
                        GradientStop {
                            color: Color::WHITE,
                            position: LengthPercentageValue::from_px(2.0),
                        },
                    ],
                })],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 5];

        render_to_buffer(&scene, &mut buffer, 5, 1, Color::BLACK);

        assert_ne!(buffer[1], pack_rgb(Color::WHITE));
        assert_eq!(buffer[2], pack_rgb(Color::WHITE));
        assert_eq!(buffer[4], pack_rgb(Color::WHITE));
    }

    #[test]
    fn radial_gradients_render_from_the_center_outward() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 5.0, 5.0)).with_style(VisualStyle {
                background_layers: vec![BackgroundLayer::RadialGradient(RadialGradient {
                    shape: RadialShape::Circle(CircleRadius::Explicit(2.0)),
                    center: GradientPoint::CENTER,
                    interpolation: GradientInterpolation::Oklab,
                    repeating: false,
                    stops: vec![
                        GradientStop {
                            color: Color::BLACK,
                            position: LengthPercentageValue::from_px(0.0),
                        },
                        GradientStop {
                            color: Color::WHITE,
                            position: LengthPercentageValue::from_px(2.0),
                        },
                    ],
                })],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 25];

        render_to_buffer(&scene, &mut buffer, 5, 5, Color::BLACK);

        assert_eq!(buffer[2 * 5 + 2], pack_rgb(Color::BLACK));
        assert_eq!(buffer[2 * 5 + 4], pack_rgb(Color::WHITE));
    }

    #[test]
    fn conic_gradients_support_multiple_angle_sectors() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 5.0, 5.0)).with_style(VisualStyle {
                background_layers: vec![BackgroundLayer::ConicGradient(ConicGradient {
                    angle: 0.0,
                    center: GradientPoint::CENTER,
                    interpolation: GradientInterpolation::Oklab,
                    repeating: false,
                    stops: vec![
                        GradientStop {
                            color: Color::rgb(255, 0, 0),
                            position: AnglePercentageValue::from_degrees(0.0),
                        },
                        GradientStop {
                            color: Color::rgb(255, 0, 0),
                            position: AnglePercentageValue::from_degrees(90.0),
                        },
                        GradientStop {
                            color: Color::rgb(0, 255, 0),
                            position: AnglePercentageValue::from_degrees(90.0),
                        },
                        GradientStop {
                            color: Color::rgb(0, 255, 0),
                            position: AnglePercentageValue::from_degrees(180.0),
                        },
                        GradientStop {
                            color: Color::rgb(0, 0, 255),
                            position: AnglePercentageValue::from_degrees(180.0),
                        },
                        GradientStop {
                            color: Color::rgb(0, 0, 255),
                            position: AnglePercentageValue::from_degrees(270.0),
                        },
                        GradientStop {
                            color: Color::rgb(255, 255, 255),
                            position: AnglePercentageValue::from_degrees(270.0),
                        },
                        GradientStop {
                            color: Color::rgb(255, 255, 255),
                            position: AnglePercentageValue::from_turns(1.0),
                        },
                    ],
                })],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 25];

        render_to_buffer(&scene, &mut buffer, 5, 5, Color::BLACK);

        assert_eq!(buffer[4], pack_rgb(Color::rgb(255, 0, 0)));
        assert_eq!(buffer[4 * 5 + 4], pack_rgb(Color::rgb(0, 255, 0)));
        assert_eq!(buffer[4 * 5], pack_rgb(Color::rgb(0, 0, 255)));
        assert_eq!(buffer[0], pack_rgb(Color::rgb(255, 255, 255)));
    }

    #[test]
    fn gallery_style_conic_gradient_changes_when_the_interpolation_mode_changes() {
        fn render_conic(interpolation: GradientInterpolation) -> Vec<u32> {
            let scene = vec![
                RenderNode::container(LayoutBox::new(0.0, 0.0, 96.0, 96.0)).with_style(
                    VisualStyle {
                        background_layers: vec![BackgroundLayer::ConicGradient(ConicGradient {
                            angle: 220.0,
                            center: GradientPoint {
                                x: LengthPercentageValue::from_fraction(0.64),
                                y: LengthPercentageValue::from_fraction(0.56),
                            },
                            interpolation,
                            repeating: false,
                            stops: vec![
                                GradientStop {
                                    color: Color::rgb(56, 189, 248),
                                    position: AnglePercentageValue::from_degrees(0.0),
                                },
                                GradientStop {
                                    color: Color::rgb(45, 212, 191),
                                    position: AnglePercentageValue::from_degrees(100.0),
                                },
                                GradientStop {
                                    color: Color::rgb(245, 158, 11),
                                    position: AnglePercentageValue::from_degrees(220.0),
                                },
                                GradientStop {
                                    color: Color::rgb(244, 114, 182),
                                    position: AnglePercentageValue::from_degrees(300.0),
                                },
                                GradientStop {
                                    color: Color::rgb(56, 189, 248),
                                    position: AnglePercentageValue::from_degrees(360.0),
                                },
                            ],
                        })],
                        ..VisualStyle::default()
                    },
                ),
            ];
            let mut buffer = vec![0_u32; 96 * 96];
            render_to_buffer(&scene, &mut buffer, 96, 96, Color::BLACK);
            buffer
        }

        let oklab = render_conic(GradientInterpolation::Oklab);
        let linear = render_conic(GradientInterpolation::LinearSrgb);
        let different_pixels = oklab
            .iter()
            .zip(&linear)
            .filter(|(left, right)| left != right)
            .count();

        assert!(different_pixels > 0);
    }

    #[test]
    fn overflow_clip_hides_child_pixels_outside_parent_bounds() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(4.0, 4.0, 6.0, 6.0))
                .with_style(VisualStyle {
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(6.0, 6.0, 10.0, 10.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(220, 38, 38)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_eq!(buffer[8 * 20 + 8], pack_rgb(Color::rgb(220, 38, 38)));
        assert_eq!(buffer[14 * 20 + 14], pack_rgb(Color::WHITE));
    }

    #[test]
    fn box_shadow_renders_behind_the_element() {
        let _shadow_cache_guard = super::shadow::lock_shadow_mask_cache_for_tests();
        let scene = vec![
            RenderNode::container(LayoutBox::new(6.0, 6.0, 6.0, 6.0)).with_style(VisualStyle {
                shadows: vec![BoxShadow {
                    color: Color::rgba(15, 23, 42, 160),
                    offset_x: 2.0,
                    offset_y: 2.0,
                    blur_radius: 0.0,
                    spread: 0.0,
                }],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_ne!(buffer[13 * 20 + 13], pack_rgb(Color::WHITE));
    }

    #[test]
    fn rounded_overflow_clip_hides_child_pixels_outside_parent_radius() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(2.0, 2.0, 12.0, 12.0))
                .with_style(VisualStyle {
                    corner_radius: CornerRadius::all(6.0),
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(2.0, 2.0, 12.0, 12.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(220, 38, 38)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_eq!(buffer[8 * 20 + 8], pack_rgb(Color::rgb(220, 38, 38)));
        assert_eq!(buffer[2 * 20 + 2], pack_rgb(Color::WHITE));
    }

    #[test]
    fn inset_box_shadow_renders_inside_rounded_element() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(2.0, 2.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::rgb(30, 64, 175)),
                corner_radius: CornerRadius::all(5.0),
                inset_shadows: vec![BoxShadow {
                    color: Color::rgb(220, 38, 38),
                    offset_x: 0.0,
                    offset_y: 0.0,
                    blur_radius: 0.0,
                    spread: 2.0,
                }],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_eq!(buffer[10 * 20 + 3], pack_rgb(Color::rgb(220, 38, 38)));
        assert_eq!(buffer[10 * 20 + 10], pack_rgb(Color::rgb(30, 64, 175)));
        assert_eq!(buffer[2 * 20 + 2], pack_rgb(Color::WHITE));
    }

    #[test]
    fn alpha_blending_uses_linear_color_space() {
        let mut buffer = vec![pack_rgb(Color::BLACK)];

        blend_pixel(&mut buffer, 1, 1, 0, 0, Color::rgba(255, 255, 255, 128));

        assert_eq!(buffer[0], pack_rgb(Color::rgb(188, 188, 188)));
    }

    #[test]
    fn rendered_text_pixels_change_when_font_family_changes() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let bundled_family = bundled_font_family();
        let baseline_style = TextStyle {
            size_px: 28.0,
            ..TextStyle::default()
        };
        let bundled_style = TextStyle {
            families: vec![FontFamily::Named(bundled_family)],
            size_px: 28.0,
            ..TextStyle::default()
        };
        let baseline_scene = text_scene(baseline_style);
        let bundled_scene = text_scene(bundled_style);
        let mut baseline_buffer = vec![0_u32; 320 * 120];
        let mut bundled_buffer = vec![0_u32; 320 * 120];

        render_to_buffer(
            &baseline_scene,
            &mut baseline_buffer,
            320,
            120,
            Color::WHITE,
        );
        render_to_buffer(&bundled_scene, &mut bundled_buffer, 320, 120, Color::WHITE);

        let different_pixels = baseline_buffer
            .iter()
            .zip(&bundled_buffer)
            .filter(|(left, right)| left != right)
            .count();

        assert_ne!(baseline_buffer, bundled_buffer);
        assert!(different_pixels > 100);
    }

    #[test]
    fn text_selection_draws_colored_background() {
        let text_style = TextStyle {
            size_px: 20.0,
            white_space: cssimpler_core::fonts::WhiteSpace::Pre,
            ..TextStyle::default()
        };
        let prefix_width = layout_text_block("A", &text_style, None).width;
        let selection_color = Color::rgb(255, 0, 153);
        let scene = vec![
            RenderNode::text(LayoutBox::new(20.0, 20.0, 120.0, 32.0), "A B")
                .with_style(VisualStyle {
                    background: Some(Color::WHITE),
                    foreground: Color::BLACK,
                    text: text_style,
                    ..VisualStyle::default()
                })
                .with_text_edit(TextEditDecoration {
                    backgrounds: None,
                    caret: None,
                    selection: Some(TextSelectionRange {
                        start: 1,
                        end: 2,
                        style: TextSelectionStyle {
                            background: selection_color,
                            foreground: Color::BLACK,
                            text_shadows: Vec::new(),
                        },
                    }),
                }),
        ];
        let mut buffer = vec![0_u32; 160 * 72];

        render_to_buffer(&scene, &mut buffer, 160, 72, Color::WHITE);

        let sample_x = (20.0 + prefix_width + 2.0).round() as usize;
        let sample_y = 26_usize;
        assert_eq!(buffer[sample_y * 160 + sample_x], pack_rgb(selection_color));
    }

    #[test]
    fn text_transform_renders_the_same_pixels_as_pretransformed_content() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let transformed_scene = text_scene_with_content(
            TextStyle {
                text_transform: TextTransform::Uppercase,
                ..TextStyle::default()
            },
            "Straße",
        );
        let literal_scene = text_scene_with_content(TextStyle::default(), "STRASSE");
        let mut transformed_buffer = vec![0_u32; 320 * 120];
        let mut literal_buffer = vec![0_u32; 320 * 120];

        render_to_buffer(
            &transformed_scene,
            &mut transformed_buffer,
            320,
            120,
            Color::WHITE,
        );
        render_to_buffer(&literal_scene, &mut literal_buffer, 320, 120, Color::WHITE);

        assert_eq!(transformed_buffer, literal_buffer);
    }

    #[test]
    fn text_stroke_renders_outline_pixels_without_extra_nodes() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let stroked_scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 320.0, 120.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(245, 247, 250)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::text(LayoutBox::new(20.0, 28.0, 280.0, 56.0), "Outline")
                        .with_style(VisualStyle {
                            foreground: Color::rgb(17, 37, 61),
                            text: TextStyle::default(),
                            text_stroke: TextStrokeStyle {
                                width: 2.0,
                                color: Some(Color::rgb(245, 158, 11)),
                            },
                            ..VisualStyle::default()
                        }),
                ),
        ];
        let baseline_outline_scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 320.0, 120.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(245, 247, 250)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::text(LayoutBox::new(20.0, 28.0, 280.0, 56.0), "Outline")
                        .with_style(VisualStyle {
                            foreground: Color::rgb(17, 37, 61),
                            text: TextStyle::default(),
                            ..VisualStyle::default()
                        }),
                ),
        ];
        let mut baseline_buffer = vec![0_u32; 320 * 120];
        let mut stroked_buffer = vec![0_u32; 320 * 120];

        render_to_buffer(
            &baseline_outline_scene,
            &mut baseline_buffer,
            320,
            120,
            Color::WHITE,
        );
        render_to_buffer(&stroked_scene, &mut stroked_buffer, 320, 120, Color::WHITE);

        let different_pixels = baseline_buffer
            .iter()
            .zip(&stroked_buffer)
            .filter(|(left, right)| left != right)
            .count();

        assert!(different_pixels > 0);
        // Glyph coverage depends on the system's generic font. A thin outline
        // can be antialiased everywhere; require orange-tinted pixels without
        // requiring a fully opaque sample. Both the fill and background have
        // increasing RGB channels, so neither can satisfy this ordering.
        assert!(stroked_buffer.iter().any(|pixel| {
            let color = unpack_rgb(*pixel);
            color.r > color.g && color.g > color.b
        }));
    }

    #[test]
    fn text_shadow_renders_glow_outside_text_bounds() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 320.0, 120.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(245, 247, 250)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::text(LayoutBox::new(40.0, 36.0, 180.0, 40.0), "Glow").with_style(
                        VisualStyle {
                            foreground: Color::rgb(17, 37, 61),
                            text: TextStyle::default(),
                            text_shadows: vec![ShadowEffect {
                                color: Some(Color::rgba(37, 99, 235, 180)),
                                offset_x: 0.0,
                                offset_y: 0.0,
                                blur_radius: 4.0,
                                spread: 2.0,
                            }],
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 320 * 120];

        render_to_buffer(&scene, &mut buffer, 320, 120, Color::WHITE);

        assert_ne!(buffer[34 * 320 + 36], pack_rgb(Color::WHITE));
    }

    #[test]
    fn visible_overflow_text_shadow_can_paint_beyond_the_text_layout_box() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let background = Color::rgb(245, 247, 250);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 240.0, 120.0))
                .with_style(VisualStyle {
                    background: Some(background),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::text(LayoutBox::new(80.0, 40.0, 84.0, 36.0), "Glow").with_style(
                        VisualStyle {
                            foreground: Color::rgb(34, 197, 94),
                            text: TextStyle::default(),
                            text_shadows: vec![ShadowEffect {
                                color: Some(Color::rgba(34, 197, 94, 200)),
                                offset_x: 0.0,
                                offset_y: 0.0,
                                blur_radius: 6.0,
                                spread: 3.0,
                            }],
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 240 * 120];

        render_to_buffer(&scene, &mut buffer, 240, 120, Color::WHITE);

        assert_ne!(buffer[48 * 240 + 76], pack_rgb(background));
    }

    #[test]
    fn clipped_text_shadow_stays_inside_the_text_layout_box() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let background = Color::rgb(245, 247, 250);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 240.0, 120.0))
                .with_style(VisualStyle {
                    background: Some(background),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::text(LayoutBox::new(80.0, 40.0, 84.0, 36.0), "Glow").with_style(
                        VisualStyle {
                            foreground: Color::rgb(34, 197, 94),
                            text: TextStyle::default(),
                            text_shadows: vec![ShadowEffect {
                                color: Some(Color::rgba(34, 197, 94, 200)),
                                offset_x: 0.0,
                                offset_y: 0.0,
                                blur_radius: 6.0,
                                spread: 3.0,
                            }],
                            overflow: Overflow::CLIP,
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 240 * 120];

        render_to_buffer(&scene, &mut buffer, 240, 120, Color::WHITE);

        assert_eq!(buffer[48 * 240 + 76], pack_rgb(background));
    }

    #[test]
    fn filter_drop_shadow_renders_for_supported_container_layers() {
        let _shadow_cache_guard = super::shadow::lock_shadow_mask_cache_for_tests();
        let scene = vec![
            RenderNode::container(LayoutBox::new(48.0, 32.0, 72.0, 44.0)).with_style(VisualStyle {
                background: Some(Color::rgb(241, 245, 249)),
                filter_drop_shadows: vec![ShadowEffect {
                    color: Some(Color::rgba(15, 23, 42, 180)),
                    offset_x: 8.0,
                    offset_y: 10.0,
                    blur_radius: 6.0,
                    spread: 0.0,
                }],
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 200 * 140];

        render_to_buffer(&scene, &mut buffer, 200, 140, Color::WHITE);

        assert_ne!(buffer[86 * 200 + 126], pack_rgb(Color::WHITE));
    }

    #[test]
    fn dispatch_click_invokes_the_hit_handler() {
        CLICK_COUNT.store(0, Ordering::SeqCst);
        let scene = vec![
            RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0))
                .on_click(increment_click_count),
        ];

        assert!(dispatch_click(&scene, 12.0, 12.0));
        assert_eq!(CLICK_COUNT.load(Ordering::SeqCst), 1);
        assert!(!dispatch_click(&scene, 80.0, 80.0));
    }

    #[test]
    fn dispatch_click_runs_captured_handler_after_scene_clone() {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let captured = count.clone();
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 40.0, 24.0)).on_click_shared(
                move || {
                    captured.fetch_add(1, Ordering::Relaxed);
                },
            ),
        ];
        let cloned_scene = scene.clone();
        assert!(dispatch_click(&cloned_scene, 12.0, 12.0));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn dispatch_click_prefers_the_topmost_child() {
        CLICK_TARGET.store(0, Ordering::SeqCst);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 80.0, 60.0))
                .on_click(mark_parent_clicked)
                .with_child(
                    RenderNode::container(LayoutBox::new(12.0, 10.0, 30.0, 20.0))
                        .on_click(mark_child_clicked),
                ),
        ];

        assert!(dispatch_click(&scene, 20.0, 18.0));
        assert_eq!(CLICK_TARGET.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn hit_testing_respects_parent_clipping() {
        CLICK_COUNT.store(0, Ordering::SeqCst);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0))
                .with_style(VisualStyle {
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(10.0, 10.0, 20.0, 20.0))
                        .on_click(increment_click_count),
                ),
        ];

        assert!(dispatch_click(&scene, 12.0, 12.0));
        assert_eq!(CLICK_COUNT.load(Ordering::SeqCst), 1);
        assert!(!dispatch_click(&scene, 28.0, 28.0));
    }

    #[test]
    fn hit_testing_reaches_visible_overflow_children() {
        CLICK_COUNT.store(0, Ordering::SeqCst);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0)).with_child(
                RenderNode::container(LayoutBox::new(4.0, 24.0, 48.0, 22.0))
                    .on_click(increment_click_count),
            ),
        ];

        assert!(dispatch_click(&scene, 12.0, 30.0));
        assert_eq!(CLICK_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(
            hit_test_element_path(&scene, 12.0, 30.0),
            Some(ElementPath {
                root: 0,
                children: vec![0],
            })
        );
    }

    #[test]
    fn dispatch_mouse_event_supports_requested_handlers() {
        EVENT_FLAGS.store(0, Ordering::SeqCst);
        let scene = vec![
            RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0))
                .on_contextmenu(mark_context_menu)
                .on_dblclick(mark_dblclick)
                .on_mousedown(mark_mouse_down)
                .on_mousemove(mark_mouse_move)
                .on_mouseup(mark_mouse_up),
        ];

        assert!(dispatch_mouse_event(
            &scene,
            12.0,
            12.0,
            MouseEventKind::ContextMenu
        ));
        assert!(dispatch_mouse_event(
            &scene,
            12.0,
            12.0,
            MouseEventKind::DblClick
        ));
        assert!(dispatch_mouse_event(
            &scene,
            12.0,
            12.0,
            MouseEventKind::MouseDown
        ));
        assert!(dispatch_mouse_event(
            &scene,
            12.0,
            12.0,
            MouseEventKind::MouseMove
        ));
        assert!(dispatch_mouse_event(
            &scene,
            12.0,
            12.0,
            MouseEventKind::MouseUp
        ));
        assert_eq!(
            EVENT_FLAGS.load(Ordering::SeqCst),
            FLAG_CONTEXT_MENU | FLAG_DBLCLICK | FLAG_MOUSE_DOWN | FLAG_MOUSE_MOVE | FLAG_MOUSE_UP
        );
    }

    #[test]
    fn hover_transition_dispatches_enter_leave_and_over_out_handlers() {
        EVENT_FLAGS.store(0, Ordering::SeqCst);
        let root_path = ElementPath::root(0);
        let child_path = root_path.with_child(0);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 80.0, 60.0))
                .with_element_path(root_path.clone())
                .on_mouseenter(mark_parent_enter)
                .on_mouseleave(mark_parent_leave)
                .with_child(
                    RenderNode::container(LayoutBox::new(12.0, 10.0, 30.0, 20.0))
                        .with_element_path(child_path.clone())
                        .on_mouseenter(mark_child_enter)
                        .on_mouseover(mark_child_over)
                        .on_mouseout(mark_child_out)
                        .on_mouseleave(mark_child_leave),
                ),
        ];

        assert!(dispatch_hover_transition_events(
            &scene,
            None,
            Some(&child_path)
        ));
        assert_eq!(
            EVENT_FLAGS.load(Ordering::SeqCst),
            FLAG_PARENT_ENTER | FLAG_CHILD_ENTER | FLAG_CHILD_OVER
        );

        EVENT_FLAGS.store(0, Ordering::SeqCst);
        assert!(dispatch_hover_transition_events(
            &scene,
            Some(&child_path),
            Some(&root_path)
        ));
        assert_eq!(
            EVENT_FLAGS.load(Ordering::SeqCst),
            FLAG_CHILD_OUT | FLAG_CHILD_LEAVE
        );

        EVENT_FLAGS.store(0, Ordering::SeqCst);
        assert!(dispatch_hover_transition_events(
            &scene,
            Some(&root_path),
            None
        ));
        assert_eq!(EVENT_FLAGS.load(Ordering::SeqCst), FLAG_PARENT_LEAVE);
    }

    #[test]
    fn hit_test_element_path_returns_the_deepest_visible_node() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 80.0, 60.0)).with_child(
                RenderNode::container(LayoutBox::new(12.0, 10.0, 30.0, 20.0))
                    .with_child(RenderNode::container(LayoutBox::new(18.0, 14.0, 8.0, 6.0))),
            ),
        ];

        assert_eq!(
            hit_test_element_path(&scene, 20.0, 18.0),
            Some(ElementPath {
                root: 0,
                children: vec![0, 0],
            })
        );
        assert_eq!(
            hit_test_element_path(&scene, 6.0, 6.0),
            Some(ElementPath::root(0))
        );
    }

    #[test]
    fn hit_test_element_path_respects_parent_clipping() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0))
                .with_style(VisualStyle {
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(RenderNode::container(LayoutBox::new(
                    10.0, 10.0, 20.0, 20.0,
                ))),
        ];

        assert_eq!(
            hit_test_element_path(&scene, 12.0, 12.0),
            Some(ElementPath {
                root: 0,
                children: vec![0],
            })
        );
        assert_eq!(hit_test_element_path(&scene, 28.0, 28.0), None);
    }

    #[test]
    fn translated_nodes_paint_at_their_transformed_screen_position() {
        let node =
            RenderNode::container(LayoutBox::new(8.0, 10.0, 8.0, 6.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                transform: Transform2D {
                    operations: vec![TransformOperation::Translate {
                        x: LengthPercentageValue::from_px(24.0),
                        y: LengthPercentageValue::ZERO,
                    }],
                    ..Transform2D::default()
                },
                ..VisualStyle::default()
            });
        let scene = vec![node.clone()];
        let mut buffer = vec![0_u32; 48 * 32];

        render_to_buffer(&scene, &mut buffer, 48, 32, Color::WHITE);

        let accent = pack_rgb(Color::rgb(40, 120, 220));

        assert_eq!(
            super::node_visual_bounds(&node),
            Some(ClipRect {
                x0: 32.0,
                y0: 10.0,
                x1: 40.0,
                y1: 16.0,
            })
        );
        assert_eq!(buffer[12 * 48 + 12], pack_rgb(Color::WHITE));
        assert_eq!(buffer[12 * 48 + 34], accent);
    }

    #[test]
    fn transformed_subtrees_promote_into_cached_surfaces() {
        let _surface_cache_guard = super::lock_subtree_surface_cache_for_tests();
        super::clear_subtree_surface_cache_for_tests();
        let scene = promoted_surface_scene(
            Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(18.0),
                    y: LengthPercentageValue::from_px(6.0),
                }],
                ..Transform2D::default()
            },
            Color::rgb(220, 38, 38),
        );
        let mut buffer = vec![0_u32; 120 * 90];

        render_to_buffer(&scene, &mut buffer, 120, 90, Color::WHITE);

        assert_eq!(super::subtree_surface_cache_builds_for_tests(), 1);
        assert!(buffer.contains(&pack_rgb(Color::rgb(220, 38, 38))));
    }

    #[test]
    fn promoted_surface_builds_use_subtree_sized_temp_buffers() {
        let _surface_cache_guard = super::lock_subtree_surface_cache_for_tests();
        super::clear_subtree_surface_cache_for_tests();
        let scene = promoted_surface_scene(
            Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(18.0),
                    y: LengthPercentageValue::from_px(6.0),
                }],
                ..Transform2D::default()
            },
            Color::rgb(220, 38, 38),
        );
        let promoted = &scene[0].children[0];
        let surface_root = super::neutralized_surface_root(promoted);
        let mut node_count = 0;
        let surface_bounds = super::cache_subtree_bounds(
            &surface_root,
            TransformMatrix3d::IDENTITY,
            None,
            false,
            &mut node_count,
        );
        let source_bounds = super::snapped_surface_source_bounds(
            surface_bounds
                .bounds
                .expect("promoted subtree should have bounds"),
            800,
            600,
        )
        .expect("promoted subtree should stay inside the viewport");
        let (surface_width, surface_height) =
            super::surface_pixel_dimensions(source_bounds, 800, 600)
                .expect("promoted subtree should resolve to local surface pixels");

        let mut buffer = vec![0_u32; 800 * 600];
        render_to_buffer(&scene, &mut buffer, 800, 600, Color::WHITE);

        let expected_temp_bytes = surface_width
            .saturating_mul(surface_height)
            .saturating_mul(std::mem::size_of::<u32>())
            .saturating_mul(2);
        let expected_surface_bytes = surface_width
            .saturating_mul(surface_height)
            .saturating_mul(std::mem::size_of::<super::LinearRgba>());

        assert_eq!(super::subtree_surface_cache_builds_for_tests(), 1);
        assert_eq!(
            super::subtree_surface_last_build_temp_bytes_for_tests(),
            expected_temp_bytes
        );
        assert_eq!(
            super::subtree_surface_last_build_surface_bytes_for_tests(),
            expected_surface_bytes
        );
        assert_eq!(
            super::subtree_surface_cache_bytes_for_tests(),
            expected_surface_bytes
        );
        assert!(
            expected_temp_bytes
                < 800_usize
                    .saturating_mul(600)
                    .saturating_mul(std::mem::size_of::<u32>())
                    .saturating_mul(2)
        );
    }

    #[test]
    fn promoted_surfaces_reuse_cached_rasters_across_transform_only_updates() {
        let _surface_cache_guard = super::lock_subtree_surface_cache_for_tests();
        super::clear_subtree_surface_cache_for_tests();
        let previous = promoted_surface_scene(
            Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(8.0),
                    y: LengthPercentageValue::from_px(4.0),
                }],
                ..Transform2D::default()
            },
            Color::rgb(22, 163, 74),
        );
        let next = promoted_surface_scene(
            Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(22.0),
                    y: LengthPercentageValue::from_px(10.0),
                }],
                ..Transform2D::default()
            },
            Color::rgb(22, 163, 74),
        );
        let mut incremental = vec![0_u32; 120 * 90];
        let mut full = vec![0_u32; 120 * 90];

        render_to_buffer(&previous, &mut incremental, 120, 90, Color::WHITE);
        assert_eq!(super::subtree_surface_cache_builds_for_tests(), 1);

        let stats = render_scene_update_internal_from_roots(
            &previous,
            &next,
            &mut incremental,
            120,
            90,
            Color::WHITE,
        );
        render_to_buffer(&next, &mut full, 120, 90, Color::WHITE);

        assert_eq!(super::subtree_surface_cache_builds_for_tests(), 1);
        assert_eq!(stats.mode, FramePaintMode::Incremental);
        assert_eq!(stats.reason, FramePaintReason::IncrementalDamage);
        assert_eq!(incremental, full);
    }

    #[test]
    fn promoted_surfaces_invalidate_when_subtree_content_changes() {
        let _surface_cache_guard = super::lock_subtree_surface_cache_for_tests();
        super::clear_subtree_surface_cache_for_tests();
        let previous = promoted_surface_scene(
            Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(12.0),
                    y: LengthPercentageValue::from_px(6.0),
                }],
                ..Transform2D::default()
            },
            Color::rgb(14, 165, 233),
        );
        let next = promoted_surface_scene(
            Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(12.0),
                    y: LengthPercentageValue::from_px(6.0),
                }],
                ..Transform2D::default()
            },
            Color::rgb(168, 85, 247),
        );
        let mut previous_buffer = vec![0_u32; 120 * 90];
        let mut next_buffer = vec![0_u32; 120 * 90];

        render_to_buffer(&previous, &mut previous_buffer, 120, 90, Color::WHITE);
        render_to_buffer(&next, &mut next_buffer, 120, 90, Color::WHITE);

        assert_eq!(super::subtree_surface_cache_builds_for_tests(), 2);
        assert_ne!(previous_buffer, next_buffer);
    }

    #[test]
    fn oversized_promoted_surfaces_are_skipped_under_budget_pressure() {
        let _surface_cache_guard = super::lock_subtree_surface_cache_for_tests();
        super::clear_subtree_surface_cache_for_tests();
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 800.0, 800.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(245, 247, 250)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(48.0, 40.0, 620.0, 620.0))
                        .with_style(VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            corner_radius: CornerRadius::all(32.0),
                            transform: Transform2D {
                                operations: vec![TransformOperation::Translate {
                                    x: LengthPercentageValue::from_px(18.0),
                                    y: LengthPercentageValue::from_px(10.0),
                                }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(120.0, 110.0, 240.0, 200.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(220, 38, 38)),
                                    corner_radius: CornerRadius::all(18.0),
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];
        let mut buffer = vec![0_u32; 800 * 800];

        render_to_buffer(&scene, &mut buffer, 800, 800, Color::WHITE);

        assert_eq!(super::subtree_surface_cache_builds_for_tests(), 0);
        assert_eq!(super::subtree_surface_cache_bytes_for_tests(), 0);
        assert_eq!(
            super::subtree_surface_last_build_surface_bytes_for_tests(),
            0
        );
        assert_eq!(super::subtree_surface_last_build_temp_bytes_for_tests(), 0);
        assert!(buffer.contains(&pack_rgb(Color::rgb(220, 38, 38))));
    }

    #[test]
    fn premultiplied_surface_sampling_preserves_edge_color() {
        let surface = super::CachedSubtreeSurface {
            source_bounds: ClipRect {
                x0: 0.0,
                y0: 0.0,
                x1: 2.0,
                y1: 1.0,
            },
            width: 2,
            height: 1,
            pixels: vec![
                super::LinearRgba {
                    r: 1.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                },
                super::LinearRgba::TRANSPARENT,
            ],
        };

        let sample = super::sample_cached_surface_bilinear(&surface, 1.0, 0.5);
        let mut buffer = vec![pack_rgb(Color::WHITE)];
        super::blend_premultiplied_linear_over(&mut buffer, 0, sample);
        let blended = super::unpack_rgb(buffer[0]).to_linear_rgba();

        assert!((sample.r - 0.5).abs() < 0.001);
        assert!((sample.a - 0.5).abs() < 0.001);
        assert!((blended.r - 1.0).abs() < 0.02);
        assert!((blended.g - 0.5).abs() < 0.05);
        assert!((blended.b - 0.5).abs() < 0.05);
    }

    #[test]
    fn rotate_y_preserves_a_wide_projected_face_under_perspective() {
        let accent = Color::rgb(16, 185, 129);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 400.0, 400.0))
                .with_style(VisualStyle {
                    perspective: Some(950.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(90.0, 60.0, 220.0, 280.0)).with_style(
                        VisualStyle {
                            background: Some(accent),
                            corner_radius: CornerRadius::all(28.0),
                            transform_style: TransformStyleMode::Preserve3d,
                            transform: Transform2D {
                                operations: vec![TransformOperation::RotateY { degrees: 15.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 400 * 400];

        render_to_buffer(&scene, &mut buffer, 400, 400, Color::WHITE);

        let accent = pack_rgb(accent);
        let mut x0 = usize::MAX;
        let mut x1 = 0usize;
        let mut hit_count = 0usize;
        for (index, pixel) in buffer.iter().copied().enumerate() {
            if pixel != accent {
                continue;
            }
            let x = index % 400;
            x0 = x0.min(x);
            x1 = x1.max(x);
            hit_count += 1;
        }

        assert!(
            hit_count > 20_000,
            "rotated face should still cover a large area"
        );
        assert!(x1 > x0, "rotated face should produce a measurable width");
        assert!(
            x1 - x0 > 150,
            "rotateY(15deg) should still look like a broad face, not a thin strip"
        );
    }

    #[test]
    fn rotate_y_face_emits_partial_edge_pixels() {
        let accent = Color::rgb(16, 185, 129);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 400.0, 400.0))
                .with_style(VisualStyle {
                    perspective: Some(950.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(90.0, 60.0, 220.0, 280.0)).with_style(
                        VisualStyle {
                            background: Some(accent),
                            corner_radius: CornerRadius::all(28.0),
                            transform_style: TransformStyleMode::Preserve3d,
                            transform: Transform2D {
                                operations: vec![TransformOperation::RotateY { degrees: 15.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 400 * 400];

        render_to_buffer(&scene, &mut buffer, 400, 400, Color::WHITE);

        let accent = pack_rgb(accent);
        let white = pack_rgb(Color::WHITE);
        assert!(
            buffer
                .iter()
                .copied()
                .any(|pixel| pixel != white && pixel != accent),
            "transformed rounded faces should now produce partially covered edge pixels"
        );
    }

    #[test]
    fn rotate_y_preserves_a_wide_projected_linear_gradient_face() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 400.0, 400.0))
                .with_style(VisualStyle {
                    perspective: Some(950.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(90.0, 60.0, 220.0, 280.0)).with_style(
                        VisualStyle {
                            corner_radius: CornerRadius::all(28.0),
                            background_layers: vec![BackgroundLayer::LinearGradient(
                                LinearGradient {
                                    direction: GradientDirection::Vertical(
                                        GradientVertical::Bottom,
                                    ),
                                    interpolation: GradientInterpolation::Oklab,
                                    repeating: false,
                                    stops: vec![
                                        GradientStop {
                                            color: Color::rgba(255, 255, 255, 96),
                                            position: LengthPercentageValue::from_fraction(0.0),
                                        },
                                        GradientStop {
                                            color: Color::rgb(16, 185, 129),
                                            position: LengthPercentageValue::from_fraction(1.0),
                                        },
                                    ],
                                },
                            )],
                            transform_style: TransformStyleMode::Preserve3d,
                            transform: Transform2D {
                                operations: vec![TransformOperation::RotateY { degrees: 15.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 400 * 400];

        render_to_buffer(&scene, &mut buffer, 400, 400, Color::WHITE);

        let white = pack_rgb(Color::WHITE);
        let mut x0 = usize::MAX;
        let mut x1 = 0usize;
        let mut hit_count = 0usize;
        for (index, pixel) in buffer.iter().copied().enumerate() {
            if pixel == white {
                continue;
            }
            let x = index % 400;
            x0 = x0.min(x);
            x1 = x1.max(x);
            hit_count += 1;
        }

        assert!(
            hit_count > 20_000,
            "rotated gradient face should still cover a large area"
        );
        assert!(
            x1 > x0,
            "rotated gradient face should produce a measurable width"
        );
        assert!(
            x1 - x0 > 150,
            "rotateY(15deg) should keep a transformed gradient broad, not collapse it"
        );
    }

    #[test]
    fn rotate_y_border_emits_partial_edge_pixels() {
        let border = Color::rgb(15, 23, 42);
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 400.0, 400.0))
                .with_style(VisualStyle {
                    perspective: Some(950.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(90.0, 60.0, 220.0, 280.0)).with_style(
                        VisualStyle {
                            border: cssimpler_core::BorderStyle {
                                color: border,
                                widths: Insets::all(6.0),
                                line_style: BorderLineStyle::Solid,
                            },
                            corner_radius: CornerRadius::all(28.0),
                            transform_style: TransformStyleMode::Preserve3d,
                            transform: Transform2D {
                                operations: vec![TransformOperation::RotateY { degrees: 15.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 400 * 400];

        render_to_buffer(&scene, &mut buffer, 400, 400, Color::WHITE);

        let border = pack_rgb(border);
        let white = pack_rgb(Color::WHITE);
        assert!(
            buffer
                .iter()
                .copied()
                .any(|pixel| pixel != white && pixel != border),
            "transformed rounded borders should now produce partially covered edge pixels"
        );
    }

    #[test]
    fn rotate_y_preserves_a_wide_projected_face_even_when_offset_far_from_origin() {
        let accent = Color::rgb(16, 185, 129);
        let scene = vec![
            RenderNode::container(LayoutBox::new(450.0, 102.0, 220.0, 382.0))
                .with_style(VisualStyle {
                    perspective: Some(950.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(450.0, 153.0, 220.0, 280.0)).with_style(
                        VisualStyle {
                            background: Some(accent),
                            corner_radius: CornerRadius::all(28.0),
                            transform_style: TransformStyleMode::Preserve3d,
                            transform: Transform2D {
                                operations: vec![TransformOperation::RotateY { degrees: 15.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 1440 * 980];

        render_to_buffer(&scene, &mut buffer, 1440, 980, Color::WHITE);

        let accent = pack_rgb(accent);
        let mut x0 = usize::MAX;
        let mut x1 = 0usize;
        let mut hit_count = 0usize;
        for (index, pixel) in buffer.iter().copied().enumerate() {
            if pixel != accent {
                continue;
            }
            let x = index % 1440;
            x0 = x0.min(x);
            x1 = x1.max(x);
            hit_count += 1;
        }

        assert!(
            hit_count > 20_000,
            "offset rotated face should still cover a large area (hits={hit_count}, x0={x0}, x1={x1})"
        );
        assert!(
            x1 - x0 > 150,
            "offset rotateY(15deg) should still look broad (hits={hit_count}, x0={x0}, x1={x1})"
        );
    }

    #[test]
    fn hit_testing_uses_inverse_rotation_for_transformed_nodes() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(20.0, 20.0, 20.0, 20.0)).with_style(VisualStyle {
                transform: Transform2D {
                    operations: vec![TransformOperation::Rotate { degrees: 45.0 }],
                    ..Transform2D::default()
                },
                ..VisualStyle::default()
            }),
        ];

        assert_eq!(
            hit_test_element_path(&scene, 30.0, 17.0),
            Some(ElementPath::root(0))
        );
        assert_eq!(hit_test_element_path(&scene, 30.0, 14.0), None);
    }

    #[test]
    fn perspective_sorts_overlapping_children_by_depth() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(10.0, 10.0, 28.0, 28.0))
                .with_style(VisualStyle {
                    perspective: Some(180.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(16.0, 16.0, 12.0, 12.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(37, 99, 235)),
                            transform: Transform2D {
                                operations: vec![TransformOperation::TranslateZ { z: 36.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(16.0, 16.0, 12.0, 12.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(220, 38, 38)),
                            transform: Transform2D {
                                operations: vec![TransformOperation::TranslateZ { z: -36.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 48 * 48];

        render_to_buffer(&scene, &mut buffer, 48, 48, Color::WHITE);

        assert_eq!(buffer[22 * 48 + 22], pack_rgb(Color::rgb(37, 99, 235)));
    }

    #[test]
    fn nested_preserve_3d_descendants_inherit_ancestor_perspective() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(8.0, 8.0, 56.0, 56.0))
                .with_style(VisualStyle {
                    perspective: Some(100.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(16.0, 16.0, 32.0, 32.0))
                        .with_style(VisualStyle {
                            transform_style: TransformStyleMode::Preserve3d,
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(30.0, 30.0, 10.0, 10.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(22, 163, 74)),
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ {
                                            z: 40.0,
                                        }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];
        let mut buffer = vec![0_u32; 80 * 80];

        render_to_buffer(&scene, &mut buffer, 80, 80, Color::WHITE);

        assert_eq!(buffer[35 * 80 + 28], pack_rgb(Color::rgb(22, 163, 74)));
        assert_eq!(buffer[35 * 80 + 24], pack_rgb(Color::WHITE));
    }

    #[test]
    fn flat_nodes_keep_local_depth_order_for_nested_3d_children() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(8.0, 8.0, 56.0, 56.0))
                .with_style(VisualStyle {
                    perspective: Some(180.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(18.0, 18.0, 24.0, 24.0))
                        .with_child(
                            RenderNode::container(LayoutBox::new(22.0, 22.0, 12.0, 12.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(37, 99, 235)),
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ {
                                            z: 28.0,
                                        }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        )
                        .with_child(
                            RenderNode::container(LayoutBox::new(22.0, 22.0, 12.0, 12.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(220, 38, 38)),
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ {
                                            z: -28.0,
                                        }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];
        let mut buffer = vec![0_u32; 80 * 80];

        render_to_buffer(&scene, &mut buffer, 80, 80, Color::WHITE);

        assert_eq!(buffer[28 * 80 + 28], pack_rgb(Color::rgb(37, 99, 235)));
    }

    #[test]
    fn hit_testing_prefers_the_frontmost_3d_child() {
        let front_path = ElementPath {
            root: 0,
            children: vec![0],
        };
        let back_path = ElementPath {
            root: 0,
            children: vec![1],
        };
        let scene = vec![
            RenderNode::container(LayoutBox::new(10.0, 10.0, 28.0, 28.0))
                .with_style(VisualStyle {
                    perspective: Some(180.0),
                    transform_style: TransformStyleMode::Preserve3d,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(16.0, 16.0, 12.0, 12.0))
                        .with_style(VisualStyle {
                            transform: Transform2D {
                                operations: vec![TransformOperation::TranslateZ { z: 36.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        })
                        .with_element_path(front_path.clone()),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(16.0, 16.0, 12.0, 12.0))
                        .with_style(VisualStyle {
                            transform: Transform2D {
                                operations: vec![TransformOperation::TranslateZ { z: -36.0 }],
                                ..Transform2D::default()
                            },
                            ..VisualStyle::default()
                        })
                        .with_element_path(back_path.clone()),
                ),
        ];

        assert_eq!(hit_test_element_path(&scene, 22.0, 22.0), Some(front_path));
    }

    #[test]
    fn resize_buffer_tracks_the_latest_window_size_without_scaling() {
        let mut width = 320;
        let mut height = 180;
        let mut buffer = vec![0_u32; width * height];

        resize_buffer(&mut buffer, &mut width, &mut height, 640, 360, Color::WHITE);

        assert_eq!(width, 640);
        assert_eq!(height, 360);
        assert_eq!(buffer.len(), 640 * 360);
    }

    #[test]
    fn visual_scene_comparison_ignores_click_handlers() {
        let left = vec![
            RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0))
                .on_click(increment_click_count),
        ];
        let right = vec![
            RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0))
                .on_click(alternate_click_handler),
        ];

        assert!(scenes_match_visuals(&left, &right));
    }

    #[test]
    fn should_present_scene_when_visuals_change() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                ..VisualStyle::default()
            }),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0)).with_style(VisualStyle {
                background: Some(Color::rgb(220, 38, 38)),
                ..VisualStyle::default()
            }),
        ];
        let previous_extracted = ExtractedScene::from_render_roots(&previous);
        let next_extracted = ExtractedScene::from_render_roots(&next);

        assert!(should_present_scene(
            Some(&previous_extracted),
            &next_extracted,
            false
        ));
        assert!(!should_present_scene(
            Some(&previous_extracted),
            &previous_extracted,
            false
        ));
    }

    #[test]
    fn should_present_scene_when_buffer_is_resized() {
        let scene = vec![RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0))];
        let extracted = ExtractedScene::from_render_roots(&scene);

        assert!(should_present_scene(Some(&extracted), &extracted, true));
    }

    #[test]
    fn drawable_viewport_size_skips_minimized_windows() {
        assert_eq!(drawable_viewport_size(0, 0), None);
        assert_eq!(drawable_viewport_size(0, 720), None);
        assert_eq!(drawable_viewport_size(1280, 0), None);
        assert_eq!(
            drawable_viewport_size(1280, 720),
            Some(ViewportSize::new(1280, 720))
        );
    }

    #[test]
    fn window_config_enables_middle_button_auto_scroll_by_default() {
        let config = WindowConfig::new("cssimpler", 960, 540);

        assert!(config.middle_button_auto_scroll);
    }

    #[test]
    fn worker_buffer_pool_trim_keeps_buffers_when_under_budget() {
        let mut pool = vec![Vec::<u32>::with_capacity(8), Vec::<u32>::with_capacity(16)];

        super::trim_worker_buffer_pool_to_budget(&mut pool, super::buffer_storage_bytes(24));

        assert_eq!(
            pool.iter().map(Vec::capacity).collect::<Vec<_>>(),
            vec![8, 16]
        );
        assert_eq!(
            super::worker_buffer_pool_reserved_bytes(&pool),
            super::buffer_storage_bytes(24)
        );
    }

    #[test]
    fn worker_buffer_pool_trim_discards_largest_buffers_first() {
        let mut pool = vec![
            Vec::<u32>::with_capacity(24),
            Vec::<u32>::with_capacity(8),
            Vec::<u32>::with_capacity(16),
        ];

        super::trim_worker_buffer_pool_to_budget(&mut pool, super::buffer_storage_bytes(24));

        assert_eq!(
            pool.iter().map(Vec::capacity).collect::<Vec<_>>(),
            vec![8, 16]
        );
        assert_eq!(
            super::worker_buffer_pool_reserved_bytes(&pool),
            super::buffer_storage_bytes(24)
        );
    }

    #[test]
    fn auto_scroll_indicator_changes_force_a_present() {
        let scene = vec![RenderNode::container(LayoutBox::new(4.0, 6.0, 40.0, 24.0))];
        let extracted = ExtractedScene::from_render_roots(&scene);

        assert!(should_present_frame(
            Some(&extracted),
            &extracted,
            None,
            Some(crate::scrollbar::AutoScrollIndicator {
                x: 24.0,
                y: 18.0,
                scale: 1.0
            }),
            false,
        ));
    }

    #[test]
    fn incremental_render_matches_full_render_when_a_node_moves() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(2.0, 2.0, 4.0, 4.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                ..VisualStyle::default()
            }),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(10.0, 2.0, 4.0, 4.0)).with_style(VisualStyle {
                background: Some(Color::rgb(40, 120, 220)),
                ..VisualStyle::default()
            }),
        ];
        let mut incremental = vec![0_u32; 20 * 20];
        let mut full = vec![0_u32; 20 * 20];

        render_to_buffer(&previous, &mut incremental, 20, 20, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 20, 20, Color::WHITE);
        render_to_buffer(&next, &mut full, 20, 20, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn incremental_render_matches_full_render_for_a_hovered_projected_card() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 420.0, 420.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(28, 28, 30)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(60.0, 50.0, 290.0, 300.0))
                        .with_style(VisualStyle {
                            perspective: Some(1000.0),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(60.0, 50.0, 290.0, 300.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(0, 230, 150)),
                                    corner_radius: CornerRadius::all(50.0),
                                    overflow: Overflow::CLIP,
                                    ..VisualStyle::default()
                                })
                                .with_child(
                                    RenderNode::container(LayoutBox::new(68.0, 58.0, 274.0, 284.0))
                                        .with_style(VisualStyle {
                                            background: Some(Color::rgba(255, 255, 255, 210)),
                                            corner_radius: CornerRadius {
                                                top_left: 55.0,
                                                top_right: -1.0,
                                                bottom_right: 55.0,
                                                bottom_left: 55.0,
                                            },
                                            transform_style: TransformStyleMode::Preserve3d,
                                            transform: Transform2D {
                                                operations: vec![TransformOperation::TranslateZ {
                                                    z: 25.0,
                                                }],
                                                ..Transform2D::default()
                                            },
                                            ..VisualStyle::default()
                                        }),
                                ),
                        ),
                ),
        ];

        let next = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 420.0, 420.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(28, 28, 30)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(60.0, 50.0, 290.0, 300.0))
                        .with_style(VisualStyle {
                            perspective: Some(1000.0),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(60.0, 50.0, 290.0, 300.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(0, 230, 150)),
                                    corner_radius: CornerRadius::all(50.0),
                                    overflow: Overflow::CLIP,
                                    transform_style: TransformStyleMode::Preserve3d,
                                    transform: Transform2D {
                                        operations: vec![
                                            TransformOperation::RotateX { degrees: 10.0 },
                                            TransformOperation::RotateY { degrees: -10.0 },
                                            TransformOperation::Matrix3d {
                                                matrix: TransformMatrix3d::scale(1.02, 1.02, 1.02),
                                            },
                                        ],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                })
                                .with_child(
                                    RenderNode::container(LayoutBox::new(68.0, 58.0, 274.0, 284.0))
                                        .with_style(VisualStyle {
                                            background: Some(Color::rgba(255, 255, 255, 210)),
                                            corner_radius: CornerRadius {
                                                top_left: 55.0,
                                                top_right: -0.8,
                                                bottom_right: 55.0,
                                                bottom_left: 55.0,
                                            },
                                            transform_style: TransformStyleMode::Preserve3d,
                                            transform: Transform2D {
                                                operations: vec![TransformOperation::TranslateZ {
                                                    z: 36.0,
                                                }],
                                                ..Transform2D::default()
                                            },
                                            ..VisualStyle::default()
                                        }),
                                ),
                        ),
                ),
        ];
        let mut incremental = vec![0_u32; 420 * 420];
        let mut full = vec![0_u32; 420 * 420];

        render_to_buffer(&previous, &mut incremental, 420, 420, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 420, 420, Color::WHITE);
        render_to_buffer(&next, &mut full, 420, 420, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn projected_dirty_regions_descend_to_transform_only_leaf_updates() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 420.0, 420.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(28, 28, 30)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(60.0, 50.0, 290.0, 300.0))
                        .with_style(VisualStyle {
                            background: Some(Color::rgb(15, 23, 42)),
                            corner_radius: CornerRadius::all(36.0),
                            perspective: Some(1000.0),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(98.0, 88.0, 170.0, 150.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(0, 230, 150)),
                                    corner_radius: CornerRadius::all(24.0),
                                    transform_style: TransformStyleMode::Preserve3d,
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 420.0, 420.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(28, 28, 30)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(60.0, 50.0, 290.0, 300.0))
                        .with_style(VisualStyle {
                            background: Some(Color::rgb(15, 23, 42)),
                            corner_radius: CornerRadius::all(36.0),
                            perspective: Some(1000.0),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(98.0, 88.0, 170.0, 150.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(0, 230, 150)),
                                    corner_radius: CornerRadius::all(24.0),
                                    transform_style: TransformStyleMode::Preserve3d,
                                    transform: Transform2D {
                                        operations: vec![
                                            TransformOperation::RotateX { degrees: 8.0 },
                                            TransformOperation::RotateY { degrees: -14.0 },
                                        ],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];

        let dirty_regions = dirty_regions_between_scenes(&previous, &next);
        let previous_bounds = super::cache_scene_subtree_bounds(&previous);
        let current_bounds = super::cache_scene_subtree_bounds(&next);
        let expected_leaf_bounds = super::union_optional_bounds(
            previous_bounds.roots[0].children[0].children[0].bounds,
            current_bounds.roots[0].children[0].children[0].bounds,
        )
        .expect("projected leaf should have bounds");
        let whole_branch_bounds = super::union_optional_bounds(
            previous_bounds.roots[0].children[0].bounds,
            current_bounds.roots[0].children[0].bounds,
        )
        .expect("projected ancestor should have bounds");

        assert_eq!(dirty_regions, vec![expected_leaf_bounds]);
        assert!(dirty_regions[0].area() < whole_branch_bounds.area());

        let mut incremental = vec![0_u32; 420 * 420];
        let mut full = vec![0_u32; 420 * 420];
        render_to_buffer(&previous, &mut incremental, 420, 420, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 420, 420, Color::WHITE);
        render_to_buffer(&next, &mut full, 420, 420, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn projected_dirty_regions_fallback_to_the_whole_branch_when_depth_order_can_change() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 320.0, 240.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(15, 23, 42)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(40.0, 30.0, 220.0, 160.0))
                        .with_style(VisualStyle {
                            background: Some(Color::rgb(30, 41, 59)),
                            corner_radius: CornerRadius::all(28.0),
                            perspective: Some(900.0),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(72.0, 52.0, 120.0, 96.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(239, 68, 68)),
                                    corner_radius: CornerRadius::all(20.0),
                                    transform_style: TransformStyleMode::Preserve3d,
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ {
                                            z: 10.0,
                                        }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        )
                        .with_child(
                            RenderNode::container(LayoutBox::new(110.0, 74.0, 120.0, 96.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(59, 130, 246)),
                                    corner_radius: CornerRadius::all(20.0),
                                    transform_style: TransformStyleMode::Preserve3d,
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ {
                                            z: 26.0,
                                        }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 320.0, 240.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(15, 23, 42)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(40.0, 30.0, 220.0, 160.0))
                        .with_style(VisualStyle {
                            background: Some(Color::rgb(30, 41, 59)),
                            corner_radius: CornerRadius::all(28.0),
                            perspective: Some(900.0),
                            ..VisualStyle::default()
                        })
                        .with_child(
                            RenderNode::container(LayoutBox::new(72.0, 52.0, 120.0, 96.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(239, 68, 68)),
                                    corner_radius: CornerRadius::all(20.0),
                                    transform_style: TransformStyleMode::Preserve3d,
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ {
                                            z: 42.0,
                                        }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        )
                        .with_child(
                            RenderNode::container(LayoutBox::new(110.0, 74.0, 120.0, 96.0))
                                .with_style(VisualStyle {
                                    background: Some(Color::rgb(59, 130, 246)),
                                    corner_radius: CornerRadius::all(20.0),
                                    transform_style: TransformStyleMode::Preserve3d,
                                    transform: Transform2D {
                                        operations: vec![TransformOperation::TranslateZ { z: 6.0 }],
                                        ..Transform2D::default()
                                    },
                                    ..VisualStyle::default()
                                }),
                        ),
                ),
        ];

        let dirty_regions = dirty_regions_between_scenes(&previous, &next);
        let previous_bounds = super::cache_scene_subtree_bounds(&previous);
        let current_bounds = super::cache_scene_subtree_bounds(&next);
        let expected_branch_bounds = super::union_optional_bounds(
            previous_bounds.roots[0].children[0].bounds,
            current_bounds.roots[0].children[0].bounds,
        )
        .expect("projected ancestor should have bounds");

        assert_eq!(dirty_regions, vec![expected_branch_bounds]);
    }

    #[test]
    fn dirty_regions_collapse_to_a_branch_when_many_children_change_inside_it() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 100.0, 100.0))
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(20, 20, 20)),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(50.0, 0.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(20, 20, 20)),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 50.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(20, 20, 20)),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(50.0, 50.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(20, 20, 20)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];

        let next = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 100.0, 100.0))
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 0.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(220, 80, 80)),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(50.0, 0.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(80, 220, 80)),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(0.0, 50.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(80, 80, 220)),
                            ..VisualStyle::default()
                        },
                    ),
                )
                .with_child(
                    RenderNode::container(LayoutBox::new(50.0, 50.0, 50.0, 50.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(20, 20, 20)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];

        let dirty_regions = dirty_regions_between_scenes(&previous, &next);

        assert_eq!(dirty_regions.len(), 1);
        let region = dirty_regions[0];
        assert_eq!(region.x0, 0.0);
        assert_eq!(region.y0, 0.0);
        assert_eq!(region.x1, 100.0);
        assert_eq!(region.y1, 100.0);
    }

    #[test]
    fn dirty_regions_do_not_collapse_to_a_huge_parent_when_children_are_sparse() {
        let previous =
            vec![
                RenderNode::container(LayoutBox::new(0.0, 0.0, 1000.0, 1000.0))
                    .with_child(
                        RenderNode::container(LayoutBox::new(0.0, 0.0, 100.0, 100.0)).with_style(
                            VisualStyle {
                                background: Some(Color::rgb(20, 20, 20)),
                                ..VisualStyle::default()
                            },
                        ),
                    )
                    .with_child(
                        RenderNode::container(LayoutBox::new(450.0, 450.0, 100.0, 100.0))
                            .with_style(VisualStyle {
                                background: Some(Color::rgb(20, 20, 20)),
                                ..VisualStyle::default()
                            }),
                    )
                    .with_child(
                        RenderNode::container(LayoutBox::new(900.0, 900.0, 100.0, 100.0))
                            .with_style(VisualStyle {
                                background: Some(Color::rgb(20, 20, 20)),
                                ..VisualStyle::default()
                            }),
                    ),
            ];

        let next =
            vec![
                RenderNode::container(LayoutBox::new(0.0, 0.0, 1000.0, 1000.0))
                    .with_child(
                        RenderNode::container(LayoutBox::new(0.0, 0.0, 100.0, 100.0)).with_style(
                            VisualStyle {
                                background: Some(Color::rgb(220, 80, 80)),
                                ..VisualStyle::default()
                            },
                        ),
                    )
                    .with_child(
                        RenderNode::container(LayoutBox::new(450.0, 450.0, 100.0, 100.0))
                            .with_style(VisualStyle {
                                background: Some(Color::rgb(80, 220, 80)),
                                ..VisualStyle::default()
                            }),
                    )
                    .with_child(
                        RenderNode::container(LayoutBox::new(900.0, 900.0, 100.0, 100.0))
                            .with_style(VisualStyle {
                                background: Some(Color::rgb(80, 80, 220)),
                                ..VisualStyle::default()
                            }),
                    ),
            ];

        let dirty_regions = dirty_regions_between_scenes(&previous, &next);

        assert_eq!(dirty_regions.len(), 3);
    }

    #[test]
    fn self_only_visual_changes_can_tighten_dirty_regions_to_own_bounds() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(20.0, 20.0, 80.0, 60.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(20, 20, 20)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(140.0, 0.0, 40.0, 40.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(20.0, 20.0, 80.0, 60.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(220, 80, 80)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(140.0, 0.0, 40.0, 40.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];

        let dirty_regions = dirty_regions_between_scenes(&previous, &next);

        assert_eq!(dirty_regions.len(), 1);
        assert_eq!(
            dirty_regions[0],
            ClipRect {
                x0: 20.0,
                y0: 20.0,
                x1: 100.0,
                y1: 80.0,
            }
        );
    }

    #[test]
    fn overflow_changes_keep_dirty_regions_at_the_subtree_union() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(20.0, 20.0, 80.0, 60.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(20, 20, 20)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(140.0, 0.0, 40.0, 40.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(20.0, 20.0, 80.0, 60.0))
                .with_style(VisualStyle {
                    background: Some(Color::rgb(20, 20, 20)),
                    overflow: Overflow::CLIP,
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(140.0, 0.0, 40.0, 40.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(40, 120, 220)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];

        let dirty_regions = dirty_regions_between_scenes(&previous, &next);

        assert_eq!(dirty_regions.len(), 1);
        assert_eq!(
            dirty_regions[0],
            ClipRect {
                x0: 20.0,
                y0: 0.0,
                x1: 180.0,
                y1: 80.0,
            }
        );
    }

    #[test]
    fn coalescing_keeps_diagonal_regions_separate_when_the_bounding_box_bloats() {
        let mut dirty_regions = vec![
            ClipRect {
                x0: 0.0,
                y0: 0.0,
                x1: 40.0,
                y1: 40.0,
            },
            ClipRect {
                x0: 30.0,
                y0: 30.0,
                x1: 70.0,
                y1: 70.0,
            },
        ];

        coalesce_dirty_regions(&mut dirty_regions);

        assert_eq!(dirty_regions.len(), 2);
    }

    #[test]
    fn nearby_horizontal_damage_merges_across_small_ui_gaps() {
        let mut dirty_regions = vec![
            ClipRect {
                x0: 10.0,
                y0: 20.0,
                x1: 134.0,
                y1: 84.0,
            },
            ClipRect {
                x0: 142.0,
                y0: 20.0,
                x1: 266.0,
                y1: 84.0,
            },
            ClipRect {
                x0: 274.0,
                y0: 20.0,
                x1: 398.0,
                y1: 84.0,
            },
        ];

        coalesce_nearby_dirty_regions(&mut dirty_regions);

        assert_eq!(dirty_regions.len(), 1);
        assert_eq!(dirty_regions[0].x0, 10.0);
        assert_eq!(dirty_regions[0].x1, 398.0);
    }

    #[test]
    fn nearby_damage_keeps_separate_rows_independent() {
        let mut dirty_regions = vec![
            ClipRect {
                x0: 10.0,
                y0: 20.0,
                x1: 134.0,
                y1: 84.0,
            },
            ClipRect {
                x0: 10.0,
                y0: 92.0,
                x1: 134.0,
                y1: 156.0,
            },
        ];

        coalesce_nearby_dirty_regions(&mut dirty_regions);

        assert_eq!(dirty_regions.len(), 2);
    }

    #[test]
    fn incremental_render_jobs_split_a_tall_dirty_region_into_bands() {
        let jobs = build_incremental_render_jobs(
            &[ClipRect {
                x0: 10.0,
                y0: 12.0,
                x1: 110.0,
                y1: 252.0,
            }],
            160,
            320,
        );

        assert_eq!(jobs.len(), 8);
        assert!(jobs[..7].iter().all(|job| job.pixel_count == 100 * 32));
        assert_eq!(jobs[7].pixel_count, 100 * 16);
    }

    #[test]
    fn incremental_fallback_pass_estimate_scales_with_parallel_workers() {
        assert_eq!(
            incremental_scene_passes_for_full_redraw_heuristic(5, 21, 4),
            6
        );
        assert_eq!(
            incremental_scene_passes_for_full_redraw_heuristic(5, 21, 1),
            5
        );
    }

    #[test]
    fn fragmented_damage_fallback_uses_parallel_pass_estimate_instead_of_total_jobs() {
        let dirty_region_count = 24;
        let dirty_pixels = 280_000;
        let scene_node_count = 800;
        let width = 960;
        let height = 540;
        let total_job_passes = 64;
        let worker_count = 8;
        let parallel_estimated_passes = incremental_scene_passes_for_full_redraw_heuristic(
            dirty_region_count,
            total_job_passes,
            worker_count,
        );

        assert_eq!(
            should_full_redraw(
                dirty_region_count,
                dirty_pixels,
                scene_node_count,
                total_job_passes,
                width,
                height,
            ),
            Some(FramePaintReason::FragmentedDamage)
        );
        assert_eq!(
            should_full_redraw(
                dirty_region_count,
                dirty_pixels,
                scene_node_count,
                parallel_estimated_passes,
                width,
                height,
            ),
            None
        );
    }

    #[test]
    fn single_large_region_does_not_force_dirty_area_limit() {
        let decision = should_full_redraw(1, 900_000, 200, 2, 1_000, 1_000);

        assert_eq!(decision, None);
    }

    #[test]
    fn multiple_large_regions_can_still_trigger_dirty_area_limit() {
        let decision = should_full_redraw(2, 900_000, 200, 2, 1_000, 1_000);

        assert_eq!(decision, Some(FramePaintReason::DirtyAreaLimit));
    }

    #[test]
    fn single_near_full_region_can_trigger_dirty_area_limit() {
        let decision = should_full_redraw(1, 950_001, 200, 2, 1_000, 1_000);

        assert_eq!(decision, Some(FramePaintReason::DirtyAreaLimit));
    }

    #[test]
    fn incremental_render_job_distribution_keeps_worker_loads_close() {
        let jobs = vec![
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 120.0,
                    y1: 80.0,
                },
                pixel_count: 9600,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 80.0,
                    x1: 120.0,
                    y1: 160.0,
                },
                pixel_count: 9600,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 120.0,
                    y0: 0.0,
                    x1: 200.0,
                    y1: 80.0,
                },
                pixel_count: 6400,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 120.0,
                    y0: 80.0,
                    x1: 200.0,
                    y1: 160.0,
                },
                pixel_count: 6400,
            },
        ];

        let groups = distribute_dirty_render_jobs(&jobs, 2);
        let loads = groups
            .iter()
            .map(|group| group.iter().map(|job| job.pixel_count).sum::<usize>())
            .collect::<Vec<_>>();

        assert_eq!(groups.len(), 2);
        assert!(loads.iter().all(|&load| load >= 12800));
        assert!(loads.iter().all(|&load| load <= 16000));
    }

    #[test]
    fn incremental_render_job_distribution_keeps_worker_row_spans_tight() {
        let jobs = vec![
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 120.0,
                    y1: 80.0,
                },
                pixel_count: 9600,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 80.0,
                    x1: 120.0,
                    y1: 160.0,
                },
                pixel_count: 9600,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 320.0,
                    x1: 120.0,
                    y1: 400.0,
                },
                pixel_count: 9600,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 400.0,
                    x1: 120.0,
                    y1: 480.0,
                },
                pixel_count: 9600,
            },
        ];

        let groups = distribute_dirty_render_jobs(&jobs, 2);
        let row_spans = groups
            .iter()
            .map(|group| {
                dirty_job_group_rows(group)
                    .expect("dirty render groups should only contain non-empty row spans")
                    .len()
            })
            .collect::<Vec<_>>();

        assert_eq!(groups.len(), 2);
        assert!(row_spans.iter().all(|&rows| rows <= 160));
    }

    #[test]
    fn incremental_worker_count_keeps_animation_bands_independent() {
        let jobs = vec![
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 306.0,
                    y1: 80.0,
                },
                pixel_count: 24_480,
            };
            4
        ];

        let workers = super::incremental_render_worker_count_with_available(&jobs, 12);

        assert_eq!(workers, 4);
    }

    #[test]
    fn incremental_worker_count_keeps_small_damage_on_one_thread() {
        let jobs = vec![
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 120.0,
                    y1: 80.0,
                },
                pixel_count: 2_400,
            };
            4
        ];

        let workers = super::incremental_render_worker_count_with_available(&jobs, 12);

        assert_eq!(workers, 1);
    }

    #[test]
    fn clip_plans_only_include_roots_that_intersect_their_damage() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 60.0, 60.0)).with_style(VisualStyle {
                background: Some(Color::rgb(220, 38, 38)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(80.0, 0.0, 60.0, 60.0)).with_style(VisualStyle {
                background: Some(Color::rgb(37, 99, 235)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(160.0, 0.0, 60.0, 60.0)).with_style(VisualStyle {
                background: Some(Color::rgb(22, 163, 74)),
                ..VisualStyle::default()
            }),
        ];
        let cached_bounds = super::cache_scene_subtree_bounds(&scene);
        let root_indices = super::root_indices_intersecting_clip(
            &scene,
            &cached_bounds.roots,
            ClipRect {
                x0: 70.0,
                y0: 0.0,
                x1: 150.0,
                y1: 80.0,
            },
        );
        let group_clip = super::dirty_job_group_clip(&[
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 70.0,
                    y0: 0.0,
                    x1: 110.0,
                    y1: 40.0,
                },
                pixel_count: 1600,
            },
            DirtyRenderJob {
                clip: ClipRect {
                    x0: 100.0,
                    y0: 40.0,
                    x1: 150.0,
                    y1: 80.0,
                },
                pixel_count: 2000,
            },
        ])
        .expect("dirty job groups should produce a union clip");

        assert_eq!(root_indices, vec![1]);
        assert_eq!(
            group_clip,
            ClipRect {
                x0: 70.0,
                y0: 0.0,
                x1: 150.0,
                y1: 80.0,
            }
        );
    }

    #[test]
    fn incremental_render_can_parallelize_a_single_large_dirty_region() {
        let _shadow_cache_guard = super::shadow::lock_shadow_mask_cache_for_tests();
        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 400.0, 400.0)).with_style(VisualStyle {
                background: Some(Color::rgb(18, 24, 38)),
                ..VisualStyle::default()
            });
        let previous = vec![
            background.clone(),
            RenderNode::container(LayoutBox::new(24.0, 40.0, 320.0, 240.0)).with_style(
                VisualStyle {
                    background: Some(Color::rgb(40, 120, 220)),
                    shadows: vec![BoxShadow {
                        color: Color::rgba(40, 120, 220, 120),
                        offset_x: 0.0,
                        offset_y: 0.0,
                        blur_radius: 8.0,
                        spread: 0.0,
                    }],
                    ..VisualStyle::default()
                },
            ),
        ];
        let next = vec![
            background,
            RenderNode::container(LayoutBox::new(24.0, 40.0, 320.0, 240.0)).with_style(
                VisualStyle {
                    background: Some(Color::rgb(220, 120, 40)),
                    shadows: vec![BoxShadow {
                        color: Color::rgba(220, 120, 40, 120),
                        offset_x: 0.0,
                        offset_y: 0.0,
                        blur_radius: 8.0,
                        spread: 0.0,
                    }],
                    ..VisualStyle::default()
                },
            ),
        ];
        let mut incremental = vec![0_u32; 400 * 400];
        let mut full = vec![0_u32; 400 * 400];

        render_to_buffer(&previous, &mut incremental, 400, 400, Color::WHITE);
        let stats = render_scene_update_internal_from_roots(
            &previous,
            &next,
            &mut incremental,
            400,
            400,
            Color::WHITE,
        );
        render_to_buffer(&next, &mut full, 400, 400, Color::WHITE);

        assert_eq!(incremental, full);
        assert_eq!(stats.mode, FramePaintMode::Incremental);
        assert_eq!(stats.reason, FramePaintReason::IncrementalDamage);
        assert_eq!(stats.damage_pixels, stats.painted_pixels);
        assert!(stats.damage_pixels > 0);
        assert_eq!(stats.scene_passes, stats.dirty_jobs);
        if thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            > 1
        {
            assert!(stats.workers > 1);
        }
    }

    #[test]
    fn fragmented_sparse_damage_can_fall_back_to_a_full_redraw() {
        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 480.0, 640.0)).with_style(VisualStyle {
                background: Some(Color::rgb(15, 23, 42)),
                ..VisualStyle::default()
            });
        let mut previous = vec![background.clone()];
        let mut next = vec![background];

        for index in 0..180 {
            let column = index % 12;
            let row = index / 12;
            let x = 260.0 + column as f32 * 16.0;
            let y = 12.0 + row as f32 * 18.0;
            let node =
                RenderNode::container(LayoutBox::new(x, y, 8.0, 8.0)).with_style(VisualStyle {
                    background: Some(Color::rgb(30, 41, 59)),
                    ..VisualStyle::default()
                });
            previous.push(node.clone());
            next.push(node);
        }

        for index in 0..42 {
            let x = 8.0 + index as f32 * 11.0;
            previous.push(
                RenderNode::container(LayoutBox::new(x, 0.0, 6.0, 640.0)).with_style(VisualStyle {
                    background: Some(Color::rgb(37, 99, 235)),
                    ..VisualStyle::default()
                }),
            );
            next.push(
                RenderNode::container(LayoutBox::new(x, 0.0, 6.0, 640.0)).with_style(VisualStyle {
                    background: Some(Color::rgb(249, 115, 22)),
                    ..VisualStyle::default()
                }),
            );
        }

        let mut incremental = vec![0_u32; 480 * 640];
        let mut full = vec![0_u32; 480 * 640];

        render_to_buffer(&previous, &mut incremental, 480, 640, Color::WHITE);
        let stats = render_scene_update_internal_from_roots(
            &previous,
            &next,
            &mut incremental,
            480,
            640,
            Color::WHITE,
        );
        render_to_buffer(&next, &mut full, 480, 640, Color::WHITE);

        assert_eq!(incremental, full);
        assert_eq!(stats.mode, FramePaintMode::Full);
        assert_eq!(stats.reason, FramePaintReason::FragmentedDamage);
        assert_eq!(stats.dirty_regions, 42);
        assert!(stats.dirty_jobs >= stats.dirty_regions);
        assert!(stats.damage_pixels < stats.painted_pixels);
        assert_eq!(
            stats.scene_passes,
            full_redraw_task_count(640, stats.workers)
        );
    }

    #[test]
    fn incremental_render_clears_shadow_pixels_and_redraws_the_background() {
        let _shadow_cache_guard = super::shadow::lock_shadow_mask_cache_for_tests();
        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0)).with_style(VisualStyle {
                background: Some(Color::rgb(226, 232, 240)),
                ..VisualStyle::default()
            });
        let previous = vec![
            background.clone(),
            RenderNode::container(LayoutBox::new(6.0, 6.0, 4.0, 4.0)).with_style(VisualStyle {
                background: Some(Color::rgb(15, 23, 42)),
                shadows: vec![BoxShadow {
                    color: Color::rgba(15, 23, 42, 140),
                    offset_x: 3.0,
                    offset_y: 3.0,
                    blur_radius: 2.0,
                    spread: 0.0,
                }],
                ..VisualStyle::default()
            }),
        ];
        let next = vec![
            background,
            RenderNode::container(LayoutBox::new(6.0, 6.0, 4.0, 4.0)).with_style(VisualStyle {
                background: Some(Color::rgb(15, 23, 42)),
                ..VisualStyle::default()
            }),
        ];
        let mut incremental = vec![0_u32; 20 * 20];
        let mut full = vec![0_u32; 20 * 20];

        render_to_buffer(&previous, &mut incremental, 20, 20, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 20, 20, Color::WHITE);
        render_to_buffer(&next, &mut full, 20, 20, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn incremental_render_matches_full_render_over_a_cached_gradient_background() {
        let _cache_guard = crate::gradient::lock_gradient_cache_for_tests();
        crate::gradient::clear_gradient_layer_cache_for_tests();

        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 96.0, 64.0)).with_style(VisualStyle {
                corner_radius: CornerRadius::all(12.0),
                background_layers: vec![
                    BackgroundLayer::RadialGradient(RadialGradient {
                        shape: RadialShape::Circle(CircleRadius::Explicit(46.0)),
                        center: GradientPoint::CENTER,
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgba(255, 255, 255, 168),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgba(255, 255, 255, 0),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    }),
                    BackgroundLayer::LinearGradient(LinearGradient {
                        direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgb(15, 23, 42),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgb(59, 130, 246),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    }),
                ],
                ..VisualStyle::default()
            });
        let previous = vec![
            background.clone(),
            RenderNode::container(LayoutBox::new(14.0, 18.0, 18.0, 18.0)).with_style(VisualStyle {
                background: Some(Color::rgba(15, 23, 42, 220)),
                ..VisualStyle::default()
            }),
        ];
        let next = vec![
            background,
            RenderNode::container(LayoutBox::new(58.0, 18.0, 18.0, 18.0)).with_style(VisualStyle {
                background: Some(Color::rgba(15, 23, 42, 220)),
                ..VisualStyle::default()
            }),
        ];
        let mut incremental = vec![0_u32; 96 * 64];
        let mut full = vec![0_u32; 96 * 64];

        render_to_buffer(&previous, &mut incremental, 96, 64, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 96, 64, Color::WHITE);

        crate::gradient::clear_gradient_layer_cache_for_tests();
        render_to_buffer(&next, &mut full, 96, 64, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn incremental_render_matches_full_render_over_a_static_gradient_background() {
        let _cache_guard = crate::gradient::lock_gradient_cache_for_tests();
        crate::gradient::clear_gradient_layer_cache_for_tests();

        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 600.0, 420.0)).with_style(VisualStyle {
                corner_radius: CornerRadius::all(20.0),
                background_layers: vec![
                    BackgroundLayer::RadialGradient(RadialGradient {
                        shape: RadialShape::Circle(CircleRadius::Explicit(240.0)),
                        center: GradientPoint::CENTER,
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgba(255, 255, 255, 156),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgba(255, 255, 255, 0),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    }),
                    BackgroundLayer::LinearGradient(LinearGradient {
                        direction: GradientDirection::Horizontal(GradientHorizontal::Right),
                        interpolation: GradientInterpolation::Oklab,
                        repeating: false,
                        stops: vec![
                            GradientStop {
                                color: Color::rgb(15, 23, 42),
                                position: LengthPercentageValue::from_fraction(0.0),
                            },
                            GradientStop {
                                color: Color::rgb(37, 99, 235),
                                position: LengthPercentageValue::from_fraction(1.0),
                            },
                        ],
                    }),
                ],
                ..VisualStyle::default()
            });
        let previous = vec![
            background.clone(),
            RenderNode::container(LayoutBox::new(64.0, 72.0, 72.0, 72.0)).with_style(VisualStyle {
                background: Some(Color::rgba(15, 23, 42, 220)),
                ..VisualStyle::default()
            }),
        ];
        let next = vec![
            background,
            RenderNode::container(LayoutBox::new(452.0, 72.0, 72.0, 72.0)).with_style(
                VisualStyle {
                    background: Some(Color::rgba(15, 23, 42, 220)),
                    ..VisualStyle::default()
                },
            ),
        ];
        let mut incremental = vec![0_u32; 600 * 420];
        let mut full = vec![0_u32; 600 * 420];

        render_to_buffer(&previous, &mut incremental, 600, 420, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 600, 420, Color::WHITE);

        crate::gradient::clear_gradient_layer_cache_for_tests();
        render_to_buffer(&next, &mut full, 600, 420, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn incremental_render_redraws_pixels_cleared_by_fractional_dirty_regions() {
        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::rgb(226, 232, 240)),
                ..VisualStyle::default()
            });
        let static_bar =
            RenderNode::container(LayoutBox::new(6.0, 4.0, 20.0, 8.0)).with_style(VisualStyle {
                background: Some(Color::rgb(15, 23, 42)),
                ..VisualStyle::default()
            });
        let previous = vec![
            background.clone(),
            static_bar.clone(),
            RenderNode::container(LayoutBox::new(10.0, 0.0, 7.2, 16.0)),
        ];
        let next = vec![
            background,
            static_bar,
            RenderNode::container(LayoutBox::new(10.0, 0.0, 11.6, 16.0)),
        ];
        let mut incremental = vec![0_u32; 32 * 16];
        let mut full = vec![0_u32; 32 * 16];

        render_to_buffer(&previous, &mut incremental, 32, 16, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 32, 16, Color::WHITE);
        render_to_buffer(&next, &mut full, 32, 16, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn incremental_render_matches_full_render_for_fractional_dirty_regions_over_text() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        let background =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 160.0, 80.0)).with_style(VisualStyle {
                background: Some(Color::rgb(245, 247, 250)),
                ..VisualStyle::default()
            });
        let text = RenderNode::text(LayoutBox::new(24.0, 20.0, 112.0, 36.0), "UIVERSE").with_style(
            VisualStyle {
                foreground: Color::rgba(255, 255, 255, 0),
                text: TextStyle {
                    size_px: 32.0,
                    ..TextStyle::default()
                },
                text_stroke: TextStrokeStyle {
                    width: 1.0,
                    color: Some(Color::rgb(15, 23, 42)),
                },
                ..VisualStyle::default()
            },
        );
        let previous = vec![
            background.clone(),
            text.clone(),
            RenderNode::container(LayoutBox::new(0.0, 0.0, 53.2, 80.0)),
        ];
        let next = vec![
            background,
            text,
            RenderNode::container(LayoutBox::new(0.0, 0.0, 57.7, 80.0)),
        ];
        let mut incremental = vec![0_u32; 160 * 80];
        let mut full = vec![0_u32; 160 * 80];

        render_to_buffer(&previous, &mut incremental, 160, 80, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 160, 80, Color::WHITE);
        render_to_buffer(&next, &mut full, 160, 80, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn incremental_render_does_not_leave_stripes_after_a_fractional_reveal_sweeps_over_text() {
        let _text_cache_guard = super::fonts::lock_text_mask_cache_for_tests();
        fn scene(reveal_width: f32) -> Vec<RenderNode> {
            vec![
                RenderNode::container(LayoutBox::new(0.0, 0.0, 200.0, 96.0)).with_style(
                    VisualStyle {
                        background: Some(Color::rgb(38, 38, 38)),
                        ..VisualStyle::default()
                    },
                ),
                RenderNode::text(LayoutBox::new(28.0, 28.0, 144.0, 40.0), "UIVERSE").with_style(
                    VisualStyle {
                        foreground: Color::rgba(255, 255, 255, 0),
                        text: TextStyle {
                            size_px: 36.0,
                            ..TextStyle::default()
                        },
                        text_stroke: TextStrokeStyle {
                            width: 1.0,
                            color: Some(Color::rgb(240, 240, 240)),
                        },
                        ..VisualStyle::default()
                    },
                ),
                RenderNode::container(LayoutBox::new(28.0, 20.0, reveal_width, 56.0)).with_style(
                    VisualStyle {
                        overflow: Overflow::CLIP,
                        ..VisualStyle::default()
                    },
                ),
            ]
        }

        let widths = [4.2, 21.4, 39.8, 58.1, 76.6, 95.2, 63.7, 27.3, 4.2];
        let mut incremental = vec![0_u32; 200 * 96];
        let mut previous = scene(widths[0]);
        render_to_buffer(&previous, &mut incremental, 200, 96, Color::WHITE);

        for width in widths.iter().copied().skip(1) {
            let next = scene(width);
            render_scene_update(&previous, &next, &mut incremental, 200, 96, Color::WHITE);
            previous = next;
        }

        let final_scene = scene(*widths.last().expect("sequence should not be empty"));
        let mut full = vec![0_u32; 200 * 96];
        render_to_buffer(&final_scene, &mut full, 200, 96, Color::WHITE);

        assert_eq!(incremental, full);
    }

    fn split_backdrop_scene(panel_style: VisualStyle) -> Vec<RenderNode> {
        let blue = Color::rgb(37, 99, 235);
        let red = Color::rgb(239, 68, 68);
        vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(blue),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(16.0, 0.0, 16.0, 16.0)).with_style(VisualStyle {
                background: Some(red),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(8.0, 4.0, 16.0, 8.0)).with_style(panel_style),
        ]
    }

    fn strip_backdrop_scene(strip_color: Color) -> Vec<RenderNode> {
        vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 32.0, 16.0)).with_style(VisualStyle {
                background: Some(Color::WHITE),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(14.0, 0.0, 2.0, 16.0)).with_style(VisualStyle {
                background: Some(strip_color),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(8.0, 4.0, 16.0, 8.0)).with_style(VisualStyle {
                backdrop_blur_radius: 3.0,
                corner_radius: CornerRadius::all(6.0),
                ..VisualStyle::default()
            }),
        ]
    }

    #[test]
    fn scene_backdrop_occlusion_clears_previous_scene_to_clear_color() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0)).with_style(VisualStyle {
                background: Some(Color::rgb(239, 68, 68)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(4.0, 4.0, 12.0, 12.0)).with_style(VisualStyle {
                backdrop_occlusion: BackdropOcclusion::Scene,
                corner_radius: CornerRadius::all(6.0),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_eq!(buffer[10 * 20 + 10], pack_rgb(Color::WHITE));
        assert_eq!(buffer[4 * 20 + 4], pack_rgb(Color::rgb(239, 68, 68)));
    }

    #[test]
    fn scene_backdrop_occlusion_does_not_clear_own_paint() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0)).with_style(VisualStyle {
                background: Some(Color::rgb(239, 68, 68)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(4.0, 4.0, 12.0, 12.0))
                .with_style(VisualStyle {
                    backdrop_occlusion: BackdropOcclusion::Scene,
                    background: Some(Color::rgb(37, 99, 235)),
                    ..VisualStyle::default()
                })
                .with_child(
                    RenderNode::container(LayoutBox::new(8.0, 8.0, 4.0, 4.0)).with_style(
                        VisualStyle {
                            background: Some(Color::rgb(34, 197, 94)),
                            ..VisualStyle::default()
                        },
                    ),
                ),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_eq!(buffer[6 * 20 + 6], pack_rgb(Color::rgb(37, 99, 235)));
        assert_eq!(buffer[9 * 20 + 9], pack_rgb(Color::rgb(34, 197, 94)));
    }

    #[test]
    fn scene_backdrop_occlusion_reveals_native_glass_alpha() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0)).with_style(VisualStyle {
                background: Some(Color::rgb(239, 68, 68)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(4.0, 4.0, 12.0, 12.0)).with_style(VisualStyle {
                backdrop_occlusion: BackdropOcclusion::Scene,
                ..VisualStyle::default()
            }),
        ];
        let extracted = ExtractedScene::from_render_roots(&scene);
        let mut buffer = vec![0_u32; 20 * 20];
        let mut alpha = vec![u8::MAX; 20 * 20];

        let _ = super::render_to_buffer_internal_with_alpha(
            &extracted,
            &mut buffer,
            20,
            20,
            Color::WHITE,
            GlassRenderMode::Native,
            Some(&mut alpha),
        );

        assert_eq!(alpha[10 * 20 + 10], 0);
        assert!(is_transparent(buffer[10 * 20 + 10]));
        assert_eq!(alpha[2 * 20 + 2], u8::MAX);
        assert_eq!(buffer[2 * 20 + 2], pack_rgb(Color::rgb(239, 68, 68)));
    }

    #[test]
    fn transformed_scene_backdrop_occlusion_uses_transformed_bounds() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 20.0, 20.0)).with_style(VisualStyle {
                background: Some(Color::rgb(239, 68, 68)),
                ..VisualStyle::default()
            }),
            RenderNode::container(LayoutBox::new(4.0, 4.0, 8.0, 8.0)).with_style(VisualStyle {
                backdrop_occlusion: BackdropOcclusion::Scene,
                transform: Transform2D {
                    operations: vec![TransformOperation::Translate {
                        x: LengthPercentageValue::from_px(4.0),
                        y: LengthPercentageValue::ZERO,
                    }],
                    ..Transform2D::default()
                },
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 20 * 20];

        render_to_buffer(&scene, &mut buffer, 20, 20, Color::WHITE);

        assert_eq!(buffer[8 * 20 + 12], pack_rgb(Color::WHITE));
        assert_eq!(buffer[8 * 20 + 6], pack_rgb(Color::rgb(239, 68, 68)));
    }

    #[test]
    fn backdrop_blur_respects_rounded_bounds() {
        let blue = Color::rgb(37, 99, 235);
        let red = Color::rgb(239, 68, 68);
        let scene = split_backdrop_scene(VisualStyle {
            backdrop_blur_radius: 2.0,
            corner_radius: CornerRadius::all(6.0),
            ..VisualStyle::default()
        });
        let mut buffer = vec![0_u32; 32 * 16];

        render_to_buffer(&scene, &mut buffer, 32, 16, Color::WHITE);

        assert_eq!(buffer[4 * 32 + 8], pack_rgb(blue));
        let center = buffer[8 * 32 + 16];
        assert_ne!(center, pack_rgb(blue));
        assert_ne!(center, pack_rgb(red));
    }

    #[test]
    fn translated_backdrop_blur_uses_the_transformed_render_path() {
        let panel_style = VisualStyle {
            backdrop_blur_radius: 2.0,
            corner_radius: CornerRadius::all(6.0),
            transform: Transform2D {
                operations: vec![TransformOperation::Translate {
                    x: LengthPercentageValue::from_px(4.0),
                    y: LengthPercentageValue::ZERO,
                }],
                ..Transform2D::default()
            },
            ..VisualStyle::default()
        };
        let transformed = split_backdrop_scene(panel_style.clone());
        let baseline = split_backdrop_scene(VisualStyle {
            transform: panel_style.transform.clone(),
            ..VisualStyle::default()
        });
        let mut transformed_buffer = vec![0_u32; 32 * 16];
        let mut baseline_buffer = vec![0_u32; 32 * 16];

        render_to_buffer(&transformed, &mut transformed_buffer, 32, 16, Color::WHITE);
        render_to_buffer(&baseline, &mut baseline_buffer, 32, 16, Color::WHITE);

        let sample = transformed_buffer[8 * 32 + 16];
        assert_ne!(sample, baseline_buffer[8 * 32 + 16]);
        assert_ne!(sample, pack_rgb(Color::rgb(37, 99, 235)));
        assert_ne!(sample, pack_rgb(Color::rgb(239, 68, 68)));
    }

    #[test]
    fn incremental_backdrop_blur_matches_full_redraw_when_backdrop_changes() {
        let previous = strip_backdrop_scene(Color::rgb(37, 99, 235));
        let next = strip_backdrop_scene(Color::rgb(239, 68, 68));
        let mut incremental = vec![0_u32; 32 * 16];
        let mut full = vec![0_u32; 32 * 16];

        render_to_buffer(&previous, &mut incremental, 32, 16, Color::WHITE);
        render_scene_update(&previous, &next, &mut incremental, 32, 16, Color::WHITE);
        render_to_buffer(&next, &mut full, 32, 16, Color::WHITE);

        assert_eq!(incremental, full);
    }

    #[test]
    fn visual_styles_match_ignoring_projection_matches_when_only_transforms_differ() {
        let base = VisualStyle {
            background: Some(Color::rgb(20, 40, 60)),
            corner_radius: CornerRadius::all(8.0),
            ..VisualStyle::default()
        };
        let mut transformed = base.clone();
        transformed.transform = Transform2D {
            operations: vec![TransformOperation::Translate {
                x: LengthPercentageValue::from_px(10.0),
                y: LengthPercentageValue::from_px(20.0),
            }],
            ..Transform2D::default()
        };
        transformed.perspective = Some(800.0);
        transformed.transform_style = TransformStyleMode::Preserve3d;

        assert!(super::visual_styles_match_ignoring_projection(
            &base,
            &transformed
        ));

        let mut color_diff = transformed.clone();
        color_diff.background = Some(Color::rgb(99, 99, 99));
        assert!(!super::visual_styles_match_ignoring_projection(
            &base,
            &color_diff
        ));
    }

    #[test]
    fn prepare_scene_diff_with_previous_bounds_reuses_cached_bounds() {
        let previous = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 100.0, 100.0)).with_style(VisualStyle {
                background: Some(Color::rgb(10, 20, 30)),
                ..VisualStyle::default()
            }),
        ];
        let next = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 100.0, 100.0)).with_style(VisualStyle {
                background: Some(Color::rgb(50, 60, 70)),
                ..VisualStyle::default()
            }),
        ];

        let precomputed_bounds = super::cache_scene_subtree_bounds(&previous);
        let diff_with_bounds = super::prepare_scene_diff_with_previous_bounds(
            &previous,
            Some(&precomputed_bounds),
            &next,
        );
        let diff_without_bounds = super::prepare_scene_diff(&previous, &next);

        assert_eq!(
            diff_with_bounds.dirty_regions,
            diff_without_bounds.dirty_regions
        );
        assert_eq!(
            diff_with_bounds.current_bounds,
            diff_without_bounds.current_bounds
        );
    }

    #[test]
    fn render_scene_update_retains_scene_bounds_in_paint_stats() {
        let scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 50.0, 50.0)).with_style(VisualStyle {
                background: Some(Color::rgb(100, 150, 200)),
                ..VisualStyle::default()
            }),
        ];
        let mut buffer = vec![0_u32; 50 * 50];
        let full_stats = super::render_to_buffer_internal_from_roots(
            &scene,
            &mut buffer,
            50,
            50,
            Color::WHITE,
            GlassRenderMode::Fallback,
        );
        assert!(full_stats.scene_bounds.is_some());

        let next_scene = vec![
            RenderNode::container(LayoutBox::new(0.0, 0.0, 50.0, 50.0)).with_style(VisualStyle {
                background: Some(Color::rgb(200, 150, 100)),
                ..VisualStyle::default()
            }),
        ];
        let inc_stats = super::render_scene_update_internal_from_roots_with_glass(
            &scene,
            full_stats.scene_bounds.as_ref(),
            &next_scene,
            &mut buffer,
            50,
            50,
            Color::WHITE,
            GlassRenderMode::Fallback,
        );
        assert!(inc_stats.scene_bounds.is_some());
    }

    #[test]
    fn coalesce_merges_large_contained_and_overlapping_regions() {
        let mut regions = vec![
            ClipRect {
                x0: 0.0,
                y0: 0.0,
                x1: 800.0,
                y1: 600.0,
            },
            ClipRect {
                x0: 50.0,
                y0: 50.0,
                x1: 200.0,
                y1: 200.0,
            },
            ClipRect {
                x0: 100.0,
                y0: 100.0,
                x1: 750.0,
                y1: 550.0,
            },
        ];

        coalesce_dirty_regions(&mut regions);

        // All child regions are within or overlapping Region 0, so they merge with zero waste.
        assert_eq!(regions.len(), 1);
        assert_eq!(
            regions[0],
            ClipRect {
                x0: 0.0,
                y0: 0.0,
                x1: 800.0,
                y1: 600.0,
            }
        );
    }

    #[test]
    fn collect_node_dirty_regions_prunes_child_regions_enclosed_by_own_bounds() {
        let prev_child =
            RenderNode::container(LayoutBox::new(10.0, 10.0, 50.0, 50.0)).with_style(VisualStyle {
                background: Some(Color::rgb(1, 2, 3)),
                ..VisualStyle::default()
            });
        let curr_child =
            RenderNode::container(LayoutBox::new(10.0, 10.0, 50.0, 50.0)).with_style(VisualStyle {
                background: Some(Color::rgb(4, 5, 6)),
                ..VisualStyle::default()
            });

        let prev_parent = RenderNode::container(LayoutBox::new(0.0, 0.0, 200.0, 200.0))
            .with_style(VisualStyle {
                background: Some(Color::rgb(10, 20, 30)),
                ..VisualStyle::default()
            })
            .with_children(vec![prev_child]);

        let curr_parent = RenderNode::container(LayoutBox::new(0.0, 0.0, 200.0, 200.0))
            .with_style(VisualStyle {
                background: Some(Color::rgb(40, 50, 60)),
                ..VisualStyle::default()
            })
            .with_children(vec![curr_child]);

        let prev_bounds = super::cache_scene_subtree_bounds(std::slice::from_ref(&prev_parent))
            .roots
            .remove(0);
        let curr_bounds = super::cache_scene_subtree_bounds(std::slice::from_ref(&curr_parent))
            .roots
            .remove(0);

        let mut dirty_regions = Vec::new();
        super::collect_node_dirty_regions(
            &prev_parent,
            &prev_bounds,
            &curr_parent,
            &curr_bounds,
            &mut dirty_regions,
        );

        // Child dirty region (10, 10, 60, 60) is fully inside parent's own bounds (0, 0, 200, 200),
        // so it is pruned and only the parent's own bounds region is emitted.
        assert_eq!(dirty_regions.len(), 1);
        assert_eq!(
            dirty_regions[0],
            ClipRect {
                x0: 0.0,
                y0: 0.0,
                x1: 200.0,
                y1: 200.0,
            }
        );
    }

    #[test]
    fn test_unpack_rgba8() {
        use super::unpack_rgba8;
        use crate::color::pack_rgb;

        let pixel = pack_rgb(Color::rgb(255, 100, 50));
        let unpacked = unpack_rgba8(pixel, None);
        assert_eq!(unpacked, [255, 100, 50, 255]);

        let unpacked_override = unpack_rgba8(pixel, Some(128));
        assert_eq!(unpacked_override, [255, 100, 50, 128]);

        let transparent_pixel = pack_rgba(Color::rgba(0, 0, 0, 0));
        let unpacked_trans = unpack_rgba8(transparent_pixel, None);
        assert_eq!(unpacked_trans, [0, 0, 0, 0]);
    }

    #[test]
    fn test_render_to_rgba8_transparent_clear_color_and_accurate_alpha() {
        use super::{render_to_rgba8, render_to_rgba8_at_scale};

        let opaque_node =
            RenderNode::container(LayoutBox::new(0.0, 0.0, 10.0, 10.0)).with_style(VisualStyle {
                background: Some(Color::rgb(255, 0, 0)),
                ..VisualStyle::default()
            });

        let translucent_node = RenderNode::container(LayoutBox::new(10.0, 0.0, 10.0, 10.0))
            .with_style(VisualStyle {
                background: Some(Color::rgba(0, 255, 0, 128)),
                ..VisualStyle::default()
            });

        let scene = vec![opaque_node, translucent_node];
        let width = 20;
        let height = 20;
        let mut rgba = vec![255u8; width * height * 4];

        render_to_rgba8(&scene, &mut rgba, width, height, Color::rgba(0, 0, 0, 0));

        // Unpainted region (x: 5, y: 15) must be strictly [0, 0, 0, 0]
        let unpainted_idx = (15 * width + 5) * 4;
        assert_eq!(
            &rgba[unpainted_idx..unpainted_idx + 4],
            &[0, 0, 0, 0],
            "unpainted region must have zero alpha and zero color"
        );

        // Opaque red region (x: 5, y: 5) must be [255, 0, 0, 255]
        let opaque_idx = (5 * width + 5) * 4;
        assert_eq!(
            &rgba[opaque_idx..opaque_idx + 4],
            &[255, 0, 0, 255],
            "opaque panel must render accurate RGBA8"
        );

        // Translucent green region (x: 15, y: 5) must have green=255 and alpha close to 128
        let trans_idx = (5 * width + 15) * 4;
        let trans_pixel = &rgba[trans_idx..trans_idx + 4];
        assert_eq!(trans_pixel[0], 0);
        assert_eq!(trans_pixel[1], 255);
        assert_eq!(trans_pixel[2], 0);
        assert!(
            (trans_pixel[3] as i32 - 128).abs() <= 1,
            "translucent panel alpha expected ~128, got {}",
            trans_pixel[3]
        );

        // Render at scale
        let mut rgba_scaled = vec![0u8; 40 * 40 * 4];
        render_to_rgba8_at_scale(
            &scene,
            &mut rgba_scaled,
            40,
            40,
            Color::rgba(0, 0, 0, 0),
            2.0,
        );
        let scaled_unpainted_idx = (30 * 40 + 10) * 4;
        assert_eq!(
            &rgba_scaled[scaled_unpainted_idx..scaled_unpainted_idx + 4],
            &[0, 0, 0, 0]
        );
        let scaled_opaque_idx = (10 * 40 + 10) * 4;
        assert_eq!(
            &rgba_scaled[scaled_opaque_idx..scaled_opaque_idx + 4],
            &[255, 0, 0, 255]
        );
    }

    #[test]
    fn test_find_element_bounds_by_id_locates_viewports() {
        use super::find_element_bounds_by_id;

        let vp_3d = RenderNode::container(LayoutBox::new(0.0, 0.0, 1280.0, 720.0))
            .with_element_id("viewport-3d");
        let vp_2d = RenderNode::container(LayoutBox::new(1280.0, 0.0, 640.0, 720.0))
            .with_element_id("#viewport-2d");

        let root = RenderNode::container(LayoutBox::new(0.0, 0.0, 1920.0, 720.0))
            .with_children(vec![vp_3d, vp_2d]);

        let scene = vec![root];

        assert_eq!(
            find_element_bounds_by_id(&scene, "viewport-3d"),
            Some(LayoutBox::new(0.0, 0.0, 1280.0, 720.0))
        );
        assert_eq!(
            find_element_bounds_by_id(&scene, "#viewport-3d"),
            Some(LayoutBox::new(0.0, 0.0, 1280.0, 720.0))
        );
        assert_eq!(
            find_element_bounds_by_id(&scene, "viewport-2d"),
            Some(LayoutBox::new(1280.0, 0.0, 640.0, 720.0))
        );
        assert_eq!(
            find_element_bounds_by_id(&scene, "#viewport-2d"),
            Some(LayoutBox::new(1280.0, 0.0, 640.0, 720.0))
        );
        assert_eq!(find_element_bounds_by_id(&scene, "unknown"), None);
    }
}

#[cfg(test)]
mod selection_paint_tests;
