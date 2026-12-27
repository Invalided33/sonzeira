//! Draws what egui wants to have on the screen, with Direct3D 11.
//!
//! Nothing is here twice: a picture is only on the graphics card, and each list
//! of a frame goes there in one piece.

use super::frame::Frame;
use anyhow::{Context, Result};
use egui::epaint::{ImageDelta, Vertex};
use egui::{ImageData, TextureId};
use std::collections::HashMap;
use std::slice::from_ref;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, s};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

const CORNER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/corner.bin"));
const PIXEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pixel.bin"));

/// As egui has its colors.
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;

struct Picture {
    texture: ID3D11Texture2D,
    view: Option<ID3D11ShaderResourceView>,
    /// It has smaller copies of itself, for places where it is much smaller.
    shrinks: bool,
}

/// Memory of the card that is written anew for every frame.
struct Buffer {
    kind: D3D11_BIND_FLAG,
    memory: Option<ID3D11Buffer>,
    size: usize,
}

pub struct Painter {
    device: ID3D11Device,
    card: ID3D11DeviceContext,
    screen: IDXGISwapChain1,
    /// What is drawn on, as long as the window has room for it.
    target: Option<ID3D11RenderTargetView>,
    size: [u32; 2],
    scale: Buffer,
    corners: Buffer,
    order: Buffer,
    pictures: HashMap<TextureId, Picture>,
}

/// What Windows calls it.
pub fn name(window: &Window) -> Result<HWND> {
    match window.window_handle()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
    .context("no window of Windows")
}

impl Painter {
    pub fn new(window: &Window) -> Result<Self> {
        let size: [u32; 2] = window.inner_size().into();
        // A minimized window has none.
        Self::on(name(window)?, size.map(|side| side.max(1)))
    }

    fn on(window: HWND, size: [u32; 2]) -> Result<Self> {
        let (device, card) = open_card()?;
        // SAFETY: the window lasts longer than this, and every description is
        // complete.
        unsafe {
            let link: IDXGIDevice1 = device.cast()?;
            // What the listener does is on the screen one frame earlier.
            link.SetMaximumFrameLatency(1)?;
            let factory: IDXGIFactory2 = link.GetAdapter()?.GetParent()?;
            let about = DXGI_SWAP_CHAIN_DESC1 {
                Width: size[0],
                Height: size[1],
                Format: FORMAT,
                SampleDesc: ONE,
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let screen = factory
                .CreateSwapChainForHwnd(&device, window, &about, None, None)
                .context("open the window for drawing")?;
            // The app has its own full screen.
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;
            let mut painter = Self {
                device,
                card,
                screen,
                target: None,
                size,
                scale: Buffer::new(D3D11_BIND_CONSTANT_BUFFER),
                corners: Buffer::new(D3D11_BIND_VERTEX_BUFFER),
                order: Buffer::new(D3D11_BIND_INDEX_BUFFER),
                pictures: HashMap::new(),
            };
            painter.prepare()?;
            Ok(painter)
        }
    }

    /// The longest side of a picture that every card of this kind can take.
    pub fn largest(&self) -> usize {
        D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION as usize
    }

    /// Whatever is the same in every frame.
    fn prepare(&mut self) -> Result<()> {
        let part = |name, at, format| D3D11_INPUT_ELEMENT_DESC {
            SemanticName: name,
            Format: format,
            AlignedByteOffset: at as u32,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            ..Default::default()
        };
        let corner = [
            part(
                s!("PLACE"),
                std::mem::offset_of!(Vertex, pos),
                DXGI_FORMAT_R32G32_FLOAT,
            ),
            part(
                s!("UV"),
                std::mem::offset_of!(Vertex, uv),
                DXGI_FORMAT_R32G32_FLOAT,
            ),
            part(s!("COLOR"), std::mem::offset_of!(Vertex, color), FORMAT),
        ];
        let clipped = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            ScissorEnable: true.into(),
            ..Default::default()
        };
        let smooth = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        // The colors of egui are multiplied by their alpha already.
        let mut blend = D3D11_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_INV_DEST_ALPHA,
            DestBlendAlpha: D3D11_BLEND_ONE,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let (mut layout, mut corners, mut pixels) = (None, None, None);
        let (mut raster, mut sampler, mut mix) = (None, None, None);
        // SAFETY: the shaders are those that `build.rs` made, and the card
        // keeps what it is given.
        unsafe {
            let device = &self.device;
            device.CreateInputLayout(&corner, CORNER, Some(&mut layout))?;
            device.CreateVertexShader(CORNER, None, Some(&mut corners))?;
            device.CreatePixelShader(PIXEL, None, Some(&mut pixels))?;
            device.CreateRasterizerState(&clipped, Some(&mut raster))?;
            device.CreateSamplerState(&smooth, Some(&mut sampler))?;
            device.CreateBlendState(&blend, Some(&mut mix))?;
            let card = &self.card;
            card.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            card.IASetInputLayout(layout.as_ref());
            card.VSSetShader(corners.as_ref(), None);
            card.PSSetShader(pixels.as_ref(), None);
            card.RSSetState(raster.as_ref());
            card.PSSetSamplers(0, Some(&[sampler]));
            card.OMSetBlendState(mix.as_ref(), None, u32::MAX);
        }
        Ok(())
    }

    fn resize(&mut self, size: [u32; 2]) -> Result<()> {
        if self.size != size {
            self.size = size;
            self.leave_target();
            // SAFETY: nobody holds the old pictures of the screen any more.
            unsafe {
                let same = DXGI_FORMAT_UNKNOWN;
                self.screen
                    .ResizeBuffers(0, size[0], size[1], same, Default::default())?;
            }
        }
        Ok(())
    }

    fn leave_target(&mut self) {
        self.target = None;
        // SAFETY: this only forgets what was drawn on.
        unsafe { self.card.OMSetRenderTargets(None, None) };
    }

    pub fn draw(&mut self, background: [f32; 4], frame: &Frame) -> Result<()> {
        self.resize(frame.size)?;
        let [x, y] = frame.scale();
        let (device, card) = (&self.device, &self.card);
        // The card only takes this by the sixteen bytes.
        self.scale.fill(device, card, &[x, y, 0.0, 0.0])?;
        self.corners.fill(device, card, &frame.mesh.vertices)?;
        self.order.fill(device, card, &frame.mesh.indices)?;

        if self.target.is_none() {
            // SAFETY: the first picture is always the one to draw on.
            unsafe {
                let page: ID3D11Texture2D = self.screen.GetBuffer(0)?;
                device.CreateRenderTargetView(&page, None, Some(&mut self.target))?;
            }
        }
        let target = self.target.as_ref().context("nothing to draw on")?;
        let [width, height] = self.size.map(|side| side as f32);
        let view = D3D11_VIEWPORT {
            Width: width,
            Height: height,
            MaxDepth: 1.0,
            ..Default::default()
        };
        // SAFETY: the lists have what the parts need, see above.
        unsafe {
            card.ClearRenderTargetView(target, &background);
            // Showing a frame takes the target away.
            card.OMSetRenderTargets(Some(from_ref(&self.target)), None);
            card.RSSetViewports(Some(&[view]));
            card.VSSetConstantBuffers(0, Some(from_ref(&self.scale.memory)));
            let stride = size_of::<Vertex>() as u32;
            card.IASetVertexBuffers(0, 1, Some(&self.corners.memory), Some(&stride), Some(&0));
            card.IASetIndexBuffer(self.order.memory.as_ref(), DXGI_FORMAT_R32_UINT, 0);
            let mut first = 0;
            for part in &frame.parts {
                let count = part.count as u32;
                if let Some(picture) = self.pictures.get(&part.picture) {
                    let [left, top, right, bottom] = part.clip.map(|side| side as i32);
                    let clip = RECT {
                        left,
                        top,
                        right,
                        bottom,
                    };
                    card.RSSetScissorRects(Some(&[clip]));
                    card.PSSetShaderResources(0, Some(from_ref(&picture.view)));
                    card.DrawIndexed(count, first, 0);
                }
                first += count;
            }
            // Or it would keep a picture that is about to go.
            card.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }

    /// Have what was drawn on the screen with the next picture of the monitor.
    /// An error means that the card is gone, with all that it had.
    pub fn show(&mut self) -> Result<()> {
        // SAFETY: the frame is complete.
        let shown = unsafe { self.screen.Present(1, DXGI_PRESENT(0)) };
        shown.ok().context("show a frame")
    }

    pub fn let_go(&mut self, id: TextureId) {
        self.pictures.remove(&id);
    }

    /// A new picture, or a part of one that is here already.
    pub fn set_picture(&mut self, id: TextureId, change: &ImageDelta) -> Result<()> {
        let ImageData::Color(image) = &change.image;
        let [width, height] = image.resolution().map(|side| side as u32);
        if width * height == 0 {
            return Ok(());
        }
        let pixels = image.pixels().as_ptr().cast();
        let row = width * size_of::<egui::Color32>() as u32;
        let [x, y] = change.pos.unwrap_or_default().map(|at| at as u32);
        if change.pos.is_none() {
            let picture = self.new_picture([width, height], change.options)?;
            self.pictures.insert(id, picture);
        }
        let picture = self.pictures.get(&id).context("a part of no picture")?;
        let part = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: x + width,
            bottom: y + height,
            back: 1,
        };
        // SAFETY: there are as many pixels as the box takes. The card has its
        // own when this returns.
        unsafe {
            let texture = &picture.texture;
            self.card
                .UpdateSubresource(texture, 0, Some(&part), pixels, row, 0);
            if let Some(view) = picture.view.as_ref().filter(|_| picture.shrinks) {
                self.card.GenerateMips(view);
            }
        }
        Ok(())
    }

    fn new_picture(&self, size: [u32; 2], options: egui::TextureOptions) -> Result<Picture> {
        let shrinks = options.mipmap_mode.is_some();
        let (levels, uses, more) = if shrinks {
            let uses = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
            (0, uses, D3D11_RESOURCE_MISC_GENERATE_MIPS)
        } else {
            (1, D3D11_BIND_SHADER_RESOURCE, Default::default())
        };
        let about = D3D11_TEXTURE2D_DESC {
            Width: size[0],
            Height: size[1],
            MipLevels: levels,
            ArraySize: 1,
            Format: FORMAT,
            SampleDesc: ONE,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: uses.0 as u32,
            MiscFlags: more.0 as u32,
            ..Default::default()
        };
        let (mut texture, mut view) = (None, None);
        // SAFETY: the description is complete.
        let texture = unsafe {
            self.device
                .CreateTexture2D(&about, None, Some(&mut texture))?;
            let texture = texture.context("no picture")?;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))?;
            texture
        };
        Ok(Picture {
            texture,
            view,
            shrinks,
        })
    }

    /// Nobody looks, so the card and its driver need no memory for frames. The
    /// next one begins with the size of the window.
    pub fn rest(&mut self) -> Result<()> {
        self.resize([1, 1])?;
        for buffer in [&mut self.corners, &mut self.order] {
            buffer.memory = None;
            buffer.size = 0;
        }
        // SAFETY: this takes away what the next frame sets again.
        unsafe {
            self.card
                .IASetVertexBuffers(0, 1, Some(&None), Some(&0), Some(&0));
            self.card.IASetIndexBuffer(None, DXGI_FORMAT_UNKNOWN, 0);
            // Whatever is gone goes with the work that is sent.
            self.card.Flush();
            self.device.cast::<IDXGIDevice3>()?.Trim();
        }
        Ok(())
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        // Until then, the card holds on to what is gone, and with it to the
        // window.
        // SAFETY: nothing is drawn after this.
        unsafe {
            self.card.ClearState();
            self.card.Flush();
        }
    }
}

/// Without any smoothing by the card. egui smooths its edges itself.
const ONE: DXGI_SAMPLE_DESC = DXGI_SAMPLE_DESC {
    Count: 1,
    Quality: 0,
};

/// The graphics card, or Windows itself where there is none that can do it.
fn open_card() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let open = |kind| {
        let (mut device, mut card) = (None, None);
        // Everything is drawn from one thread, so the driver needs no others.
        let how = D3D11_CREATE_DEVICE_SINGLETHREADED
            | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
        let levels = [D3D_FEATURE_LEVEL_11_0];
        // SAFETY: there is a place for each answer.
        unsafe {
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                how,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut card),
            )?;
        }
        device.zip(card).context("no graphics card")
    };
    open(D3D_DRIVER_TYPE_HARDWARE).or_else(|error| {
        log::warn!("Windows draws without the graphics card: {error:#}");
        open(D3D_DRIVER_TYPE_WARP)
    })
}

impl Buffer {
    fn new(kind: D3D11_BIND_FLAG) -> Self {
        Self {
            kind,
            memory: None,
            size: 0,
        }
    }

    fn fill<T: bytemuck::NoUninit>(
        &mut self,
        device: &ID3D11Device,
        card: &ID3D11DeviceContext,
        list: &[T],
    ) -> Result<()> {
        let list: &[u8] = bytemuck::cast_slice(list);
        let size = list.len();
        if size == 0 {
            return Ok(());
        }
        if self.size < size {
            let about = D3D11_BUFFER_DESC {
                ByteWidth: u32::try_from(size)?,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: self.kind.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            self.memory = None;
            // SAFETY: the description is complete.
            unsafe { device.CreateBuffer(&about, None, Some(&mut self.memory))? };
            self.size = size;
        }
        let memory = self.memory.as_ref().context("no memory on the card")?;
        let mut open = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: it has room for the list, and is closed before it is used.
        unsafe {
            card.Map(memory, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut open))?;
            let to = open.pData.cast::<u8>();
            to.copy_from_nonoverlapping(list.as_ptr(), size);
            card.Unmap(memory, 0);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::ClippedShape;
    use egui::{Color32, ColorImage, Pos2, Rect, Shape, pos2};
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow};

    /// A window that nobody ever sees.
    fn painter(size: [u32; 2]) -> (Painter, HWND) {
        let class = windows_sys::core::w!("STATIC");
        let none = std::ptr::null_mut();
        // SAFETY: Windows knows this class, and copies its name.
        let window = unsafe {
            let title = std::ptr::null();
            CreateWindowExW(
                0,
                class,
                title,
                0,
                0,
                0,
                9,
                9,
                none,
                none,
                none,
                title.cast(),
            )
        };
        (Painter::on(HWND(window), size).unwrap(), HWND(window))
    }

    impl Painter {
        /// What the last call of `draw` has made.
        pub fn read(&self) -> ColorImage {
            let [width, height] = self.size.map(|side| side as usize);
            let mut pixels = Vec::new();
            // SAFETY: the copy can be read, and has as many rows as it says.
            unsafe {
                let page: ID3D11Texture2D = self.screen.GetBuffer(0).unwrap();
                let mut about = D3D11_TEXTURE2D_DESC::default();
                page.GetDesc(&mut about);
                about.Usage = D3D11_USAGE_STAGING;
                about.BindFlags = 0;
                about.MiscFlags = 0;
                about.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut copy = None;
                self.device
                    .CreateTexture2D(&about, None, Some(&mut copy))
                    .unwrap();
                let copy = copy.unwrap();
                self.card.CopyResource(&copy, &page);
                let mut open = D3D11_MAPPED_SUBRESOURCE::default();
                let read = D3D11_MAP_READ;
                self.card.Map(&copy, 0, read, 0, Some(&mut open)).unwrap();
                for y in 0..height {
                    let row = open.pData.cast::<u8>().add(y * open.RowPitch as usize);
                    let row = std::slice::from_raw_parts(row.cast::<Color32>(), width);
                    pixels.extend_from_slice(row);
                }
                self.card.Unmap(&copy, 0);
            }
            ColorImage::new([width, height], pixels)
        }
    }

    fn part(picture: TextureId, place: Rect, clip_rect: Rect, color: Color32) -> ClippedShape {
        let whole = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        ClippedShape {
            clip_rect,
            shape: Shape::image(picture, place, whole, color),
            transform_after_tessellation: Default::default(),
        }
    }

    fn square(at: f32, side: f32) -> Rect {
        Rect::from_min_size(pos2(at, at), egui::Vec2::splat(side))
    }

    #[test]
    fn every_pixel_gets_what_egui_wants() {
        let (mut painter, window) = painter([40, 40]);
        let [white, chess] = [TextureId::Managed(1), TextureId::Managed(2)];
        let smooth = egui::TextureOptions::LINEAR;
        let fill = |side, color| ColorImage::filled([side; 2], color);
        let mut hand_over = |id, picture| painter.set_picture(id, &picture).unwrap();
        let gray = fill(2, Color32::from_gray(100));
        hand_over(white, ImageDelta::full(gray, smooth));
        // A part takes the place of what was there.
        for at in [[0, 0], [1, 0], [0, 1], [1, 1]] {
            let one = fill(1, Color32::WHITE);
            hand_over(white, ImageDelta::partial(at, one, smooth));
        }
        // Much smaller on the screen, all of its pixels count.
        let mut squares = fill(64, Color32::WHITE);
        let dark = |i: usize| (i % 64 + i / 64).is_multiple_of(2);
        for (_, pixel) in (squares.pixels_mut().iter_mut().enumerate()).filter(|(i, _)| dark(*i)) {
            *pixel = Color32::BLACK;
        }
        let mips = smooth.with_mipmap_mode(Some(egui::TextureFilter::Linear));
        hand_over(chess, ImageDelta::full(squares, mips));

        let all = square(0.0, 20.0);
        let half = Color32::from_rgba_unmultiplied(0, 0, 255, 128);
        let parts = vec![
            part(white, square(0.0, 10.0), all, Color32::RED),
            part(white, square(5.0, 10.0), square(0.0, 10.0), half),
            part(chess, square(16.0, 4.0), all, Color32::WHITE),
        ];
        let ctx = egui::Context::default();
        let mut first = ctx.run_ui(Default::default(), |_| {});
        first.textures_delta.clear();
        let mut frame = Frame {
            size: [40, 40],
            pixels_per_point: 2.0,
            ..Default::default()
        };
        frame.fill(&ctx, parts);
        painter.draw([0.0, 1.0, 0.0, 1.0], &frame).unwrap();
        let image = painter.read();
        let is = |x, y, [red, green, blue]: [u8; 3]| {
            let color = image[(x, y)];
            let near = [(color.r(), red), (color.g(), green), (color.b(), blue)];
            let near = near.iter().all(|(a, b)| a.abs_diff(*b) <= 2);
            assert!(near, "{x} {y}: {color:?}");
        };
        is(2, 2, [255, 0, 0]);
        is(9, 9, [255, 0, 0]);
        // Half of the blue over the red, up to the end of its clip.
        is(10, 10, [127, 0, 128]);
        is(19, 19, [127, 0, 128]);
        is(20, 20, [0, 255, 0]);
        is(21, 5, [0, 255, 0]);
        is(35, 35, [127, 127, 127]);

        // Nothing is left behind, and the next page has another size.
        painter.show().unwrap();
        painter.let_go(white);
        painter.let_go(chess);
        assert!(painter.pictures.is_empty());
        painter.rest().unwrap();
        assert!(painter.corners.memory.is_none() && painter.order.memory.is_none());
        frame.size = [30, 50];
        painter.draw([0.0, 0.0, 1.0, 1.0], &frame).unwrap();
        assert_eq!(painter.read()[(29, 49)], Color32::BLUE);
        painter.show().unwrap();
        drop(painter);
        // SAFETY: nobody draws on it any more.
        unsafe { DestroyWindow(window.0) };
    }
}
