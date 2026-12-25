use ffi::Gles2;

use super::{stats::COUNTERS, *};
use std::{
    sync::{Arc, Condvar},
    time::Duration,
};

/// A handle to a GLES texture
///
/// The texture can be used with the same [`GlesRenderer`] it was created with, or one using a
/// shared [`EGLContext`].
#[derive(Debug, Clone)]
pub struct GlesTexture(pub(super) Arc<GlesTextureInternal>);

impl GlesTexture {
    /// Create a GlesTexture from a raw gl texture id.
    ///
    /// It is expected to not be external or y_inverted.
    ///
    /// Ownership over the texture is taken by the renderer, you should not free the texture yourself.
    ///
    /// # Safety
    ///
    /// The renderer cannot make sure `tex` is a valid texture id.
    pub unsafe fn from_raw(
        renderer: &GlesRenderer,
        internal_format: Option<ffi::types::GLenum>,
        opaque: bool,
        tex: ffi::types::GLuint,
        size: Size<i32, BufferCoord>,
    ) -> GlesTexture {
        GlesTexture(Arc::new(GlesTextureInternal {
            texture: tex,
            sync: RwLock::default(),
            format: internal_format,
            has_alpha: !opaque,
            is_external: false,
            y_inverted: false,
            size,
            egl_images: None,
            destruction_callback_sender: renderer.gles_cleanup().sender.clone(),
        }))
    }

    /// OpenGL texture id of this texture
    ///
    /// This id will become invalid, when the GlesTexture is dropped and does not transfer ownership.
    pub fn tex_id(&self) -> ffi::types::GLuint {
        self.0.texture
    }

    /// Whether the texture is upside down
    pub fn is_y_inverted(&self) -> bool {
        self.0.y_inverted
    }

    /// Whether this is the only reference to this texture (strong or weak)
    ///
    /// Note that this tracks only references to this Smithay object (that you can get by cloning
    /// it). If you make a reference via OpenGL directly somehow, you need to keep track of it on
    /// your own.
    pub fn is_unique_reference(&mut self) -> bool {
        Arc::get_mut(&mut self.0).is_some()
    }
}

/// Commands of one context up to a certain point
#[derive(Debug, Clone)]
pub(super) enum Fence {
    Gl(Arc<GlFence>),
    Egl(EGLFence),
}

#[derive(Debug)]
pub(super) struct GlFence {
    sync: ffi::types::GLsync,
    destruction_callback_sender: Sender<CleanupResource>,
}
unsafe impl Send for GlFence {}
unsafe impl Sync for GlFence {}

impl Drop for GlFence {
    fn drop(&mut self) {
        let _ = self
            .destruction_callback_sender
            .send(CleanupResource::Sync(self.sync as *const _));
    }
}

impl Fence {
    /// Drivers submit everything they have for this if the context is shared, so it is expensive.
    pub(super) fn new_gl(gl: &Gles2, destruction_callback_sender: Sender<CleanupResource>) -> Self {
        COUNTERS.fences.add();
        Fence::Gl(Arc::new(GlFence {
            sync: unsafe { gl.FenceSync(ffi::SYNC_GPU_COMMANDS_COMPLETE, 0) },
            destruction_callback_sender,
        }))
    }

    /// Later commands of the current context wait for it. Returns `true` if it has been reached already.
    fn wait(&self, gl: &Gles2, egl: &EGLContext) -> bool {
        let is_reached = match self {
            Fence::Gl(fence) => {
                let status = unsafe { gl.ClientWaitSync(fence.sync, 0, 0) };
                matches!(status, ffi::ALREADY_SIGNALED | ffi::CONDITION_SATISFIED)
            }
            Fence::Egl(fence) => matches!(fence.client_wait(Some(Duration::ZERO), false), Ok(true)),
        };
        if is_reached {
            return true;
        }
        COUNTERS.waits.add();
        match self {
            Fence::Gl(fence) => unsafe { gl.WaitSync(fence.sync, 0, ffi::TIMEOUT_IGNORED) },
            Fence::Egl(fence) => {
                if fence.wait(egl.display()).is_err() {
                    let _ = fence.client_wait(None, false);
                }
            }
        }
        false
    }
}

/// Everything one renderer reads until it finishes its frame, which gets a single fence.
///
/// A fence for each draw would be simpler, but with shared contexts it makes drivers submit each draw on
/// its own. A tiled GPU then loads and stores the whole target every time.
#[derive(Debug)]
pub(super) struct Reads {
    renderer: u64,
    /// `None` until the frame is finished
    fence: Mutex<Option<Fence>>,
    finished: Condvar,
}

impl Reads {
    pub(super) fn new(renderer: u64) -> Arc<Self> {
        Arc::new(Self {
            renderer,
            fence: Mutex::new(None),
            finished: Condvar::new(),
        })
    }

    pub(super) fn finish(&self, fence: Fence) {
        *self.fence.lock().unwrap() = Some(fence);
        self.finished.notify_all();
    }
}

/// A frame that takes longer has other problems than a torn texture.
const FRAME_TIMEOUT: Duration = Duration::from_millis(100);

/// When other contexts may use a texture. Commands of the same context are in order anyway.
#[derive(Debug, Default)]
pub(super) struct TextureSync {
    /// The last reads of each renderer
    reads: Mutex<Vec<Arc<Reads>>>,
    /// The last write, and the renderer that did it
    write: Mutex<Option<(u64, Fence)>>,
}

impl TextureSync {
    pub(super) fn wait_for_write(&self, renderer: u64, gl: &Gles2, egl: &EGLContext) {
        let mut write = self.write.lock().unwrap();
        if let Some((writer, fence)) = &*write
            && *writer != renderer
            && fence.wait(gl, egl)
        {
            *write = None;
        }
    }

    /// The texture is read by the frame that `reads` belongs to.
    pub(super) fn update_read(&self, reads: &Arc<Reads>) {
        let mut last = self.reads.lock().unwrap();
        match last.iter_mut().find(|last| last.renderer == reads.renderer) {
            // What this context did before is done before.
            Some(last) => {
                if !Arc::ptr_eq(last, reads) {
                    *last = reads.clone();
                }
            }
            None => last.push(reads.clone()),
        }
    }

    pub(super) fn wait_for_all(&mut self, renderer: u64, gl: &Gles2, egl: &EGLContext) {
        for reads in self.reads.get_mut().unwrap().drain(..) {
            if reads.renderer != renderer
                && let Some(fence) = &*reads.fence.lock().unwrap()
            {
                fence.wait(gl, egl);
            }
        }
        self.wait_for_write(renderer, gl, egl);
    }

    pub(super) fn update_write(&mut self, renderer: u64, fence: Fence) {
        *self.write.get_mut().unwrap() = Some((renderer, fence));
    }
}

/// Lock a texture that `renderer` is going to change.
///
/// Another thread may be drawing with it and have no fence yet. This waits for the end of that frame, and must do so
/// before it has the lock, as that frame may still need it.
pub(super) fn lock_for_write(sync: &RwLock<TextureSync>, renderer: u64) -> RwLockWriteGuard<'_, TextureSync> {
    let unfinished = {
        let sync = sync.read().unwrap();
        let reads = sync.reads.lock().unwrap();
        (reads.iter())
            .filter(|reads| reads.renderer != renderer && reads.fence.lock().unwrap().is_none())
            .cloned()
            .collect::<Vec<_>>()
    };
    for reads in unfinished {
        let fence = reads.fence.lock().unwrap();
        let _ = reads
            .finished
            .wait_timeout_while(fence, FRAME_TIMEOUT, |fence| fence.is_none());
    }
    sync.write().unwrap()
}

#[derive(Debug)]
pub(super) struct GlesTextureInternal {
    pub(super) texture: ffi::types::GLuint,
    pub(super) sync: RwLock<TextureSync>,
    pub(super) format: Option<ffi::types::GLenum>,
    pub(super) has_alpha: bool,
    pub(super) is_external: bool,
    pub(super) y_inverted: bool,
    pub(super) size: Size<i32, BufferCoord>,
    pub(super) egl_images: Option<Vec<EGLImage>>,
    pub(super) destruction_callback_sender: Sender<CleanupResource>,
}
unsafe impl Send for GlesTextureInternal {}
unsafe impl Sync for GlesTextureInternal {}

impl Drop for GlesTextureInternal {
    fn drop(&mut self) {
        let _ = self
            .destruction_callback_sender
            .send(CleanupResource::Texture(self.texture));
        if let Some(images) = self.egl_images.take() {
            for image in images {
                let _ = self
                    .destruction_callback_sender
                    .send(CleanupResource::EGLImage(image));
            }
        }
    }
}

impl Texture for GlesTexture {
    fn width(&self) -> u32 {
        self.0.size.w as u32
    }
    fn height(&self) -> u32 {
        self.0.size.h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.0.size
    }
    fn format(&self) -> Option<Fourcc> {
        let fmt = gl_internal_format_to_fourcc(self.0.format?);
        if self.0.has_alpha {
            fmt
        } else {
            fmt.and_then(get_opaque)
        }
    }
}

/// Texture mapping of a GLES2 texture
#[derive(Debug)]
pub struct GlesMapping {
    pub(super) pbo: ffi::types::GLuint,
    pub(super) format: ffi::types::GLenum,
    pub(super) layout: ffi::types::GLenum,
    pub(super) has_alpha: bool,
    pub(super) size: Size<i32, BufferCoord>,
    pub(super) mapping: AtomicPtr<std::ffi::c_void>,
    pub(super) destruction_callback_sender: Sender<CleanupResource>,
}

impl Texture for GlesMapping {
    fn width(&self) -> u32 {
        self.size.w as u32
    }
    fn height(&self) -> u32 {
        self.size.h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.size
    }
    fn format(&self) -> Option<Fourcc> {
        let fmt = gl_read_format_to_fourcc(self.format, self.layout);
        if self.has_alpha {
            fmt
        } else {
            fmt.and_then(get_opaque)
        }
    }
}
impl TextureMapping for GlesMapping {
    fn flipped(&self) -> bool {
        true
    }
    fn format(&self) -> Fourcc {
        Texture::format(self).expect("Should never happen")
    }
}

impl Drop for GlesMapping {
    fn drop(&mut self) {
        let _ = self.destruction_callback_sender.send(CleanupResource::Mapping(
            self.pbo,
            self.mapping.load(Ordering::SeqCst),
        ));
    }
}
