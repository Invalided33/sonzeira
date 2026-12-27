//! Draws what egui wants to have on the screen, with OpenGL ES.
//!
//! Every phone has that, while one in eleven had no Vulkan in November 2025.
//! Both libraries are a part of Android, and nothing has to be looked up in them
//! by name.
//!
//! Nothing is here twice: a picture is only on the graphics card, and each list
//! of a frame goes there in one piece. Those cards take much longer when a list
//! changes several times in a frame, or when they have to open their memory.

use super::frame::Frame;
use anyhow::{Context as _, Result, bail};
use egui::epaint::{ImageDelta, Vertex};
use egui::{ImageData, TextureId};
use std::collections::HashMap;
use std::ffi::{CStr, c_int, c_uint, c_void};
use std::mem::offset_of;
use std::ptr::{null, null_mut};
use system::*;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

const SHADERS: &str = include_str!("draw.glsl");
/// The same in both versions of the language. Phones that only know the old one
/// are rare, but there are some, and the emulator can be like that.
const OLD: [&str; 2] = [
    "#version 100\n#define CORNER\n#define IN attribute\n#define OUT varying\n",
    "#version 100\n#define IN varying\n#define SAMPLE texture2D\n#define PIXEL gl_FragColor\n",
];
const NEW: [&str; 2] = [
    "#version 300 es\n#define CORNER\n#define IN in\n#define OUT out\n",
    "#version 300 es\n#define IN in\n#define SAMPLE texture\n#define PIXEL pixel\n\
     out mediump vec4 pixel;\n",
];

pub struct Painter {
    display: Handle,
    context: Handle,
    screen: Handle,
    /// Where the shader has the size of the window.
    scale: c_int,
    largest: usize,
    pictures: HashMap<TextureId, c_uint>,
}

impl Painter {
    pub fn new(window: &Window) -> Result<Self> {
        let RawWindowHandle::AndroidNdk(window) = window.window_handle()?.as_raw() else {
            bail!("no window of Android");
        };
        let window = window.a_native_window.as_ptr();
        // SAFETY: Android keeps the window until this is dropped, see
        // `suspended`, and every list ends as it should.
        unsafe {
            let display = eglGetDisplay(null_mut());
            done(eglInitialize(display, null_mut(), null_mut())).context("find the card")?;
            let mut painter = Self {
                display,
                context: null_mut(),
                screen: null_mut(),
                scale: 0,
                largest: 0,
                pictures: HashMap::new(),
            };
            let format = plainest(display)?;
            let version = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            painter.context = eglCreateContext(display, format, null_mut(), version.as_ptr());
            painter.screen = eglCreateWindowSurface(display, format, window, null());
            let (screen, context) = (painter.screen, painter.context);
            done(eglMakeCurrent(display, screen, screen, context))
                .context("open the window for drawing")?;
            painter.prepare()?;
            Ok(painter)
        }
    }

    /// Whatever is the same in every frame.
    unsafe fn prepare(&mut self) -> Result<()> {
        // SAFETY: the card waits for this, and copies what it is given.
        unsafe {
            let version = CStr::from_ptr(glGetString(GL_VERSION));
            let is_old = version.to_bytes().starts_with(b"OpenGL ES 2");
            let heads = if is_old { OLD } else { NEW };
            let program = glCreateProgram();
            for (kind, head) in [GL_VERTEX_SHADER, GL_FRAGMENT_SHADER]
                .into_iter()
                .zip(heads)
            {
                let shader = glCreateShader(kind);
                let parts = [head, SHADERS];
                let lengths = parts.map(|part| part.len() as c_int);
                glShaderSource(shader, 2, parts.map(str::as_ptr).as_ptr(), lengths.as_ptr());
                glCompileShader(shader);
                glAttachShader(program, shader);
                // It goes when the program does.
                glDeleteShader(shader);
            }
            let stride = size_of::<Vertex>() as c_int;
            let mut buffers = [0; 2];
            glGenBuffers(2, buffers.as_mut_ptr());
            glBindBuffer(GL_ARRAY_BUFFER, buffers[0]);
            glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, buffers[1]);
            let corner = [
                (c"place", 2, GL_FLOAT, offset_of!(Vertex, pos)),
                (c"uv", 2, GL_FLOAT, offset_of!(Vertex, uv)),
                (c"color", 4, GL_UNSIGNED_BYTE, offset_of!(Vertex, color)),
            ];
            for (at, (name, count, kind, offset)) in (0..).zip(corner) {
                glBindAttribLocation(program, at, name.as_ptr());
                glEnableVertexAttribArray(at);
                // Whole numbers become parts of one.
                let offset = offset as *const c_void;
                glVertexAttribPointer(at, count, kind, 1, stride, offset);
            }
            glLinkProgram(program);
            let mut linked = 0;
            glGetProgramiv(program, GL_LINK_STATUS, &mut linked);
            if linked == 0 {
                bail!("{version:?} does not know how to draw");
            }
            glUseProgram(program);
            self.scale = glGetUniformLocation(program, c"scale".as_ptr());
            glEnable(GL_BLEND);
            // The colors of egui are multiplied by their alpha already.
            glBlendFuncSeparate(
                GL_ONE,
                GL_ONE_MINUS_SRC_ALPHA,
                GL_ONE_MINUS_DST_ALPHA,
                GL_ONE,
            );
            let mut largest = 0;
            glGetIntegerv(GL_MAX_TEXTURE_SIZE, &mut largest);
            self.largest = largest as usize;
        }
        Ok(())
    }

    /// The longest side of a picture that this card can take.
    pub fn largest(&self) -> usize {
        self.largest
    }

    pub fn draw(&mut self, background: [f32; 4], frame: &Frame) -> Result<()> {
        let [red, green, blue, alpha] = background;
        let [width, height] = frame.size.map(|side| side as c_int);
        let [x, y] = frame.scale();
        let corners: &[u8] = bytemuck::cast_slice(&frame.mesh.vertices);
        let order: &[u8] = bytemuck::cast_slice(&frame.mesh.indices);
        // SAFETY: the card has its own lists when this returns, and they are as
        // long as the parts need.
        unsafe {
            for (kind, list) in [(GL_ARRAY_BUFFER, corners), (GL_ELEMENT_ARRAY_BUFFER, order)] {
                let size = list.len() as isize;
                glBufferData(kind, size, list.as_ptr().cast(), GL_STREAM_DRAW);
            }
            glViewport(0, 0, width, height);
            glUniform2f(self.scale, x, y);
            // This would only reach as far as the last clip.
            glDisable(GL_SCISSOR_TEST);
            glClearColor(red, green, blue, alpha);
            glClear(GL_COLOR_BUFFER_BIT);
            glEnable(GL_SCISSOR_TEST);
            let mut first = 0;
            for part in &frame.parts {
                if let Some(picture) = self.pictures.get(&part.picture) {
                    let [left, top, right, bottom] = part.clip.map(|side| side as c_int);
                    // The first row is the lowest one here.
                    glScissor(left, height - bottom, right - left, bottom - top);
                    glBindTexture(GL_TEXTURE_2D, *picture);
                    let (count, first) = (part.count as c_int, first as *const c_void);
                    glDrawElements(GL_TRIANGLES, count, GL_UNSIGNED_INT, first);
                }
                first += part.count * size_of::<u32>();
            }
        }
        Ok(())
    }

    /// Have what was drawn on the screen with its next picture. An error means
    /// that the card is gone, with all that it had.
    pub fn show(&mut self) -> Result<()> {
        // SAFETY: the frame is complete.
        done(unsafe { eglSwapBuffers(self.display, self.screen) }).context("show a frame")
    }

    pub fn let_go(&mut self, id: TextureId) {
        if let Some(picture) = self.pictures.remove(&id) {
            // SAFETY: the card keeps it until the frame is drawn.
            unsafe { glDeleteTextures(1, &picture) };
        }
    }

    /// A new picture, or a part of one that is here already.
    pub fn set_picture(&mut self, id: TextureId, change: &ImageDelta) -> Result<()> {
        let ImageData::Color(image) = &change.image;
        let [width, height] = image.resolution().map(|side| side as c_int);
        if width * height == 0 {
            return Ok(());
        }
        let pixels = image.pixels().as_ptr().cast();
        let shrinks = change.options.mipmap_mode.is_some();
        // SAFETY: there are as many pixels as the sides say. The card has its
        // own when this returns.
        unsafe {
            if let Some(at) = change.pos {
                let picture = self.pictures.get(&id).context("a part of no picture")?;
                glBindTexture(GL_TEXTURE_2D, *picture);
                let [x, y] = at.map(|at| at as c_int);
                glTexSubImage2D(
                    GL_TEXTURE_2D,
                    0,
                    x,
                    y,
                    width,
                    height,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    pixels,
                );
            } else {
                let mut picture = 0;
                glGenTextures(1, &mut picture);
                if let Some(old) = self.pictures.insert(id, picture) {
                    glDeleteTextures(1, &old);
                }
                glBindTexture(GL_TEXTURE_2D, picture);
                let smaller = if shrinks {
                    GL_LINEAR_MIPMAP_LINEAR
                } else {
                    GL_LINEAR
                };
                for (what, how) in [
                    (GL_TEXTURE_MIN_FILTER, smaller),
                    (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
                    (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                    (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
                ] {
                    glTexParameteri(GL_TEXTURE_2D, what, how);
                }
                glTexImage2D(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as c_int,
                    width,
                    height,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    pixels,
                );
            }
            // Smaller copies of it, for places where it is much smaller.
            if shrinks {
                glGenerateMipmap(GL_TEXTURE_2D);
            }
        }
        Ok(())
    }
}

impl Drop for Painter {
    /// Everything on the card goes with the context, and what the driver keeps
    /// for itself as well.
    fn drop(&mut self) {
        // SAFETY: nothing is drawn after this.
        unsafe {
            eglMakeCurrent(self.display, null_mut(), null_mut(), null_mut());
            eglDestroySurface(self.display, self.screen);
            eglDestroyContext(self.display, self.context);
            eglTerminate(self.display);
            eglReleaseThread();
        }
    }
}

/// The least that can hold a picture with eight bits for each color. Asked for
/// that, Android names those with more of them first.
unsafe fn plainest(display: Handle) -> Result<Handle> {
    let wanted = [
        EGL_SURFACE_TYPE,
        EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE,
        EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE,
        8,
        EGL_GREEN_SIZE,
        8,
        EGL_BLUE_SIZE,
        8,
        EGL_NONE,
    ];
    // SAFETY: the list ends as it should, and has room for as many as it says.
    let formats = unsafe {
        let mut count = 0;
        done(eglChooseConfig(
            display,
            wanted.as_ptr(),
            null_mut(),
            0,
            &mut count,
        ))?;
        let mut formats = vec![null_mut(); count as usize];
        let room = formats.as_mut_ptr();
        done(eglChooseConfig(
            display,
            wanted.as_ptr(),
            room,
            count,
            &mut count,
        ))?;
        formats
    };
    let has = |format, what| {
        let mut has = 0;
        // SAFETY: the format is one of those.
        unsafe { eglGetConfigAttrib(display, format, what, &mut has) };
        has
    };
    let plain = formats.into_iter().min_by_key(|format| {
        let is_slow = has(*format, EGL_CONFIG_CAVEAT) != EGL_NONE;
        let colors = [EGL_RED_SIZE, EGL_GREEN_SIZE, EGL_BLUE_SIZE, EGL_ALPHA_SIZE];
        let more = [EGL_DEPTH_SIZE, EGL_STENCIL_SIZE, EGL_SAMPLES];
        let bits = colors.iter().chain(&more).map(|what| has(*format, *what));
        (is_slow, bits.sum::<c_int>())
    });
    plain.context("no picture has the colors")
}

/// What Android says after each step.
fn done(answer: c_uint) -> Result<()> {
    if answer == 0 {
        // SAFETY: this only reads a number.
        bail!("EGL says {:#x}", unsafe { eglGetError() });
    }
    Ok(())
}

/// What is used here of the two libraries, as their headers in the NDK have it.
mod system {
    use std::ffi::{c_char, c_int, c_uchar, c_uint, c_void};

    pub type Handle = *mut c_void;

    pub const EGL_ALPHA_SIZE: c_int = 0x3021;
    pub const EGL_BLUE_SIZE: c_int = 0x3022;
    pub const EGL_GREEN_SIZE: c_int = 0x3023;
    pub const EGL_RED_SIZE: c_int = 0x3024;
    pub const EGL_DEPTH_SIZE: c_int = 0x3025;
    pub const EGL_STENCIL_SIZE: c_int = 0x3026;
    pub const EGL_CONFIG_CAVEAT: c_int = 0x3027;
    pub const EGL_SAMPLES: c_int = 0x3031;
    pub const EGL_SURFACE_TYPE: c_int = 0x3033;
    pub const EGL_NONE: c_int = 0x3038;
    pub const EGL_RENDERABLE_TYPE: c_int = 0x3040;
    pub const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
    pub const EGL_WINDOW_BIT: c_int = 0x0004;
    pub const EGL_OPENGL_ES2_BIT: c_int = 0x0004;

    #[link(name = "EGL")]
    unsafe extern "C" {
        pub fn eglGetError() -> c_int;
        pub fn eglGetDisplay(id: *mut c_void) -> Handle;
        pub fn eglInitialize(display: Handle, major: *mut c_int, minor: *mut c_int) -> c_uint;
        pub fn eglTerminate(display: Handle) -> c_uint;
        pub fn eglReleaseThread() -> c_uint;
        pub fn eglChooseConfig(
            display: Handle,
            wanted: *const c_int,
            configs: *mut Handle,
            room: c_int,
            count: *mut c_int,
        ) -> c_uint;
        pub fn eglGetConfigAttrib(
            display: Handle,
            config: Handle,
            what: c_int,
            value: *mut c_int,
        ) -> c_uint;
        pub fn eglCreateContext(
            display: Handle,
            config: Handle,
            share: Handle,
            wanted: *const c_int,
        ) -> Handle;
        pub fn eglDestroyContext(display: Handle, context: Handle) -> c_uint;
        pub fn eglCreateWindowSurface(
            display: Handle,
            config: Handle,
            window: *mut c_void,
            wanted: *const c_int,
        ) -> Handle;
        pub fn eglDestroySurface(display: Handle, surface: Handle) -> c_uint;
        pub fn eglMakeCurrent(
            display: Handle,
            draw: Handle,
            read: Handle,
            context: Handle,
        ) -> c_uint;
        pub fn eglSwapBuffers(display: Handle, surface: Handle) -> c_uint;
    }

    pub const GL_ONE: c_uint = 1;
    pub const GL_TRIANGLES: c_uint = 0x0004;
    pub const GL_ONE_MINUS_SRC_ALPHA: c_uint = 0x0303;
    pub const GL_ONE_MINUS_DST_ALPHA: c_uint = 0x0305;
    pub const GL_BLEND: c_uint = 0x0be2;
    pub const GL_SCISSOR_TEST: c_uint = 0x0c11;
    pub const GL_MAX_TEXTURE_SIZE: c_uint = 0x0d33;
    pub const GL_TEXTURE_2D: c_uint = 0x0de1;
    pub const GL_UNSIGNED_BYTE: c_uint = 0x1401;
    pub const GL_UNSIGNED_INT: c_uint = 0x1405;
    pub const GL_FLOAT: c_uint = 0x1406;
    pub const GL_RGBA: c_uint = 0x1908;
    pub const GL_VERSION: c_uint = 0x1f02;
    pub const GL_LINEAR: c_int = 0x2601;
    pub const GL_LINEAR_MIPMAP_LINEAR: c_int = 0x2703;
    pub const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
    pub const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
    pub const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
    pub const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
    pub const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
    pub const GL_CLAMP_TO_EDGE: c_int = 0x812f;
    pub const GL_ARRAY_BUFFER: c_uint = 0x8892;
    pub const GL_ELEMENT_ARRAY_BUFFER: c_uint = 0x8893;
    pub const GL_STREAM_DRAW: c_uint = 0x88e0;
    pub const GL_FRAGMENT_SHADER: c_uint = 0x8b30;
    pub const GL_VERTEX_SHADER: c_uint = 0x8b31;
    pub const GL_LINK_STATUS: c_uint = 0x8b82;

    #[link(name = "GLESv2")]
    unsafe extern "C" {
        pub fn glGetString(what: c_uint) -> *const c_char;
        pub fn glGetIntegerv(what: c_uint, value: *mut c_int);
        pub fn glEnable(what: c_uint);
        pub fn glDisable(what: c_uint);
        pub fn glBlendFuncSeparate(from: c_uint, onto: c_uint, alpha: c_uint, below: c_uint);

        pub fn glCreateProgram() -> c_uint;
        pub fn glCreateShader(kind: c_uint) -> c_uint;
        pub fn glShaderSource(
            shader: c_uint,
            count: c_int,
            parts: *const *const u8,
            lengths: *const c_int,
        );
        pub fn glCompileShader(shader: c_uint);
        pub fn glAttachShader(program: c_uint, shader: c_uint);
        pub fn glDeleteShader(shader: c_uint);
        pub fn glBindAttribLocation(program: c_uint, at: c_uint, name: *const c_char);
        pub fn glLinkProgram(program: c_uint);
        pub fn glGetProgramiv(program: c_uint, what: c_uint, value: *mut c_int);
        pub fn glUseProgram(program: c_uint);
        pub fn glGetUniformLocation(program: c_uint, name: *const c_char) -> c_int;
        pub fn glUniform2f(at: c_int, x: f32, y: f32);

        pub fn glGenBuffers(count: c_int, buffers: *mut c_uint);
        pub fn glBindBuffer(kind: c_uint, buffer: c_uint);
        pub fn glBufferData(kind: c_uint, size: isize, data: *const c_void, usage: c_uint);
        pub fn glEnableVertexAttribArray(at: c_uint);
        pub fn glVertexAttribPointer(
            at: c_uint,
            count: c_int,
            kind: c_uint,
            is_part_of_one: c_uchar,
            stride: c_int,
            offset: *const c_void,
        );

        pub fn glGenTextures(count: c_int, textures: *mut c_uint);
        pub fn glDeleteTextures(count: c_int, textures: *const c_uint);
        pub fn glBindTexture(kind: c_uint, texture: c_uint);
        pub fn glTexParameteri(kind: c_uint, what: c_uint, how: c_int);
        pub fn glTexImage2D(
            kind: c_uint,
            level: c_int,
            format: c_int,
            width: c_int,
            height: c_int,
            border: c_int,
            has: c_uint,
            each: c_uint,
            pixels: *const c_void,
        );
        pub fn glTexSubImage2D(
            kind: c_uint,
            level: c_int,
            x: c_int,
            y: c_int,
            width: c_int,
            height: c_int,
            has: c_uint,
            each: c_uint,
            pixels: *const c_void,
        );
        pub fn glGenerateMipmap(kind: c_uint);

        pub fn glViewport(x: c_int, y: c_int, width: c_int, height: c_int);
        pub fn glScissor(x: c_int, y: c_int, width: c_int, height: c_int);
        pub fn glClearColor(red: f32, green: f32, blue: f32, alpha: f32);
        pub fn glClear(what: c_uint);
        pub fn glDrawElements(shape: c_uint, count: c_int, kind: c_uint, offset: *const c_void);
    }
}
