//! The plot renderer: anti-aliased lines and rounded blocks in OpenGL.
//!
//! Each line segment is an instanced quad with a distance-to-segment coverage. Segments
//! of one line overlap at every joint, so blending them directly would thicken the edges.
//! Instead, coverage is first collected with `MAX` blending, four lines at a time in the
//! channels of one texture, and then composited in the line colours. The finished plots
//! stay in a texture, so frames that only move the cursor cost a textured quad for each.
//!
//! All plots share these textures, since each change to another one is work for the processor.

use eframe::{
    egui::{PaintCallbackInfo, Rect},
    egui_glow::{Painter, ShaderVersion},
    glow::{self, HasContext},
};
use std::{ops::Range, sync::Arc};

pub struct Line {
    /// Part of `Scene::points`.
    pub points: Range<usize>,
    /// RGBA, not premultiplied.
    pub color: [f32; 4],
    pub half_width: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Block {
    pub rect: [f32; 4],
    pub color: [f32; 4],
}

/// Everything to draw in one plot, in physical pixels from its top left corner.
#[derive(Default)]
pub struct Scene {
    /// Changes whenever the content does.
    pub key: u64,
    pub size: [i32; 2],
    /// Lines are cut off below this; the lanes follow.
    pub line_height: i32,
    pub points: Vec<crate::draw::Point>,
    pub lines: Vec<Line>,
    pub blocks: Vec<Block>,
}

/// A plot on the screen.
pub struct Placed {
    pub id: u64,
    /// In points.
    pub area: Rect,
    pub scene: Arc<Scene>,
}

struct Target {
    texture: glow::Texture,
    frame: glow::Framebuffer,
    size: [i32; 2],
}

/// A program and the places of its uniforms.
struct Program<const N: usize> {
    program: glow::Program,
    uniforms: [Option<glow::UniformLocation>; N],
}

struct Pipeline {
    /// `size`, `half_width` and `slot`.
    lines: Program<3>,
    line_vao: glow::VertexArray,
    /// `size` and `radius`.
    blocks: Program<2>,
    block_vao: glow::VertexArray,
    /// `coverage` and `colors`.
    mix: Program<2>,
    /// `sheet` and `shift`.
    copy: Program<2>,
    empty_vao: glow::VertexArray,
    /// For the blocks, and for the points of each plot that changed.
    buffers: Vec<glow::Buffer>,
    coverage: Target,
    /// The finished plots, one above the other.
    sheet: Target,
}

/// The part of the sheet with a plot.
#[derive(Clone, Copy, PartialEq)]
struct Layer {
    id: u64,
    key: u64,
    size: [i32; 2],
    /// Its lowest row.
    at: i32,
}

#[derive(Default)]
pub struct Gpu {
    pipeline: Option<Pipeline>,
    layers: Vec<Layer>,
    pub error: Option<String>,
}

const LINE_VS: &str = "
in vec3 a;
in vec3 b;
uniform vec2 size;
uniform float half_width;
out vec2 pos;
flat out vec4 ends;
flat out float strength;
void main() {
    strength = b.z;
    if (a.x > 1e20 || b.x > 1e20) {
        gl_Position = vec4(2.0, 2.0, 0.0, 1.0);
        pos = vec2(0.0);
        ends = vec4(0.0);
        return;
    }
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    vec2 d = b.xy - a.xy;
    float len = length(d);
    vec2 t = len > 1e-3 ? d / len : vec2(1.0, 0.0);
    vec2 n = vec2(-t.y, t.x);
    float r = half_width + 1.0;
    pos = mix(a.xy - t * r, b.xy + t * r, corner.x) + n * r * (corner.y * 2.0 - 1.0);
    ends = vec4(a.xy, b.xy);
    gl_Position = vec4(pos.x / size.x * 2.0 - 1.0, 1.0 - pos.y / size.y * 2.0, 0.0, 1.0);
}";

const LINE_FS: &str = "
in vec2 pos;
flat in vec4 ends;
flat in float strength;
uniform float half_width;
uniform vec4 slot;
out vec4 result;
void main() {
    vec2 d = ends.zw - ends.xy;
    vec2 p = pos - ends.xy;
    float h = clamp(dot(p, d) / max(dot(d, d), 1e-6), 0.0, 1.0);
    float c = clamp(half_width + 0.5 - length(p - d * h), 0.0, 1.0);
    result = slot * strength * c;
}";

const BLOCK_VS: &str = "
in vec4 rect;
in vec4 color;
uniform vec2 size;
out vec2 pos;
flat out vec4 box;
flat out vec4 tint;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    pos = mix(rect.xy - 1.0, rect.zw + 1.0, corner);
    box = rect;
    tint = color;
    gl_Position = vec4(pos.x / size.x * 2.0 - 1.0, 1.0 - pos.y / size.y * 2.0, 0.0, 1.0);
}";

const BLOCK_FS: &str = "
in vec2 pos;
flat in vec4 box;
flat in vec4 tint;
uniform float radius;
out vec4 result;
void main() {
    vec2 half_size = (box.zw - box.xy) * 0.5;
    float r = min(radius, min(half_size.x, half_size.y));
    vec2 q = abs(pos - (box.xy + box.zw) * 0.5) - half_size + r;
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    float alpha = tint.a * clamp(0.5 - d, 0.0, 1.0);
    result = vec4(tint.rgb * alpha, alpha);
}";

const QUAD_VS: &str = "
out vec2 uv;
void main() {
    uv = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1)) * 2.0;
    gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0);
}";

const MIX_FS: &str = "
uniform sampler2D coverage;
uniform vec4 colors[4];
out vec4 result;
in vec2 uv;
void main() {
    vec4 c = texelFetch(coverage, ivec2(gl_FragCoord.xy), 0);
    result = vec4(0.0);
    for (int i = 0; i < 4; i++) {
        float alpha = c[i] * colors[i].a;
        result = result * (1.0 - alpha) + vec4(colors[i].rgb * alpha, alpha);
    }
}";

const COPY_FS: &str = "
uniform sampler2D sheet;
uniform ivec2 shift;
in vec2 uv;
out vec4 result;
void main() {
    result = texelFetch(sheet, ivec2(gl_FragCoord.xy) + shift, 0);
}";

fn bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: only used with arrays of f32, which have no padding.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), size_of_val(v)) }
}

unsafe fn program<const N: usize>(
    gl: &glow::Context,
    header: &str,
    vs: &str,
    fs: &str,
    inputs: &[&str],
    uniforms: [&str; N],
) -> Result<Program<N>, String> {
    unsafe {
        let p = gl.create_program()?;
        let mut shaders = Vec::new();
        for (kind, src) in [(glow::VERTEX_SHADER, vs), (glow::FRAGMENT_SHADER, fs)] {
            let s = gl.create_shader(kind)?;
            gl.shader_source(s, &format!("{header}{src}"));
            gl.compile_shader(s);
            if !gl.get_shader_compile_status(s) {
                return Err(gl.get_shader_info_log(s));
            }
            gl.attach_shader(p, s);
            shaders.push(s);
        }
        for (i, name) in inputs.iter().enumerate() {
            gl.bind_attrib_location(p, i as u32, name);
        }
        gl.link_program(p);
        if !gl.get_program_link_status(p) {
            return Err(gl.get_program_info_log(p));
        }
        shaders.into_iter().for_each(|s| gl.delete_shader(s));
        Ok(Program { program: p, uniforms: uniforms.map(|name| gl.get_uniform_location(p, name)) })
    }
}

impl Target {
    unsafe fn new(gl: &glow::Context, size: [i32; 2]) -> Result<Self, String> {
        unsafe {
            let texture = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for (k, v) in [
                (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
            }
            let data = glow::PixelUnpackData::Slice(None);
            let format = glow::RGBA8 as i32;
            gl.tex_image_2d(glow::TEXTURE_2D, 0, format, size[0], size[1], 0, glow::RGBA, glow::UNSIGNED_BYTE, data);
            let frame = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(frame));
            let slot = glow::COLOR_ATTACHMENT0;
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, slot, glow::TEXTURE_2D, Some(texture), 0);
            match gl.check_framebuffer_status(glow::FRAMEBUFFER) {
                glow::FRAMEBUFFER_COMPLETE => Ok(Self { texture, frame, size }),
                e => Err(format!("Framebuffer status {e:#x}")),
            }
        }
    }

    unsafe fn free(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_framebuffer(self.frame);
            gl.delete_texture(self.texture);
        }
    }

    /// Makes room for `size`, which may lose the content.
    unsafe fn hold(&mut self, gl: &glow::Context, size: [i32; 2]) -> Result<(), String> {
        let grown = [0, 1].map(|i| size[i].max(self.size[i]));
        if grown != self.size {
            unsafe {
                self.free(gl);
                *self = Self::new(gl, grown)?;
            }
        }
        Ok(())
    }
}

impl Pipeline {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        unsafe {
            let header = match ShaderVersion::get(gl) {
                ShaderVersion::Es300 | ShaderVersion::Es100 => {
                    "#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\n"
                }
                _ => "#version 150\n",
            };
            let vao = || -> Result<glow::VertexArray, String> {
                let vao = gl.create_vertex_array()?;
                gl.bind_vertex_array(Some(vao));
                for i in 0..2 {
                    gl.enable_vertex_attrib_array(i);
                    gl.vertex_attrib_divisor(i, 1);
                }
                Ok(vao)
            };
            Ok(Self {
                lines: program(gl, header, LINE_VS, LINE_FS, &["a", "b"], ["size", "half_width", "slot"])?,
                line_vao: vao()?,
                blocks: program(gl, header, BLOCK_VS, BLOCK_FS, &["rect", "color"], ["size", "radius"])?,
                block_vao: vao()?,
                mix: program(gl, header, QUAD_VS, MIX_FS, &[], ["coverage", "colors"])?,
                copy: program(gl, header, QUAD_VS, COPY_FS, &[], ["sheet", "shift"])?,
                empty_vao: gl.create_vertex_array()?,
                buffers: vec![gl.create_buffer()?],
                coverage: Target::new(gl, [16, 16])?,
                sheet: Target::new(gl, [16, 16])?,
            })
        }
    }

    /// Draws some plots in their parts of the sheet. `all` if nothing else is in it.
    unsafe fn render(&mut self, gl: &glow::Context, plots: &[(Layer, &Scene)], all: bool) -> Result<(), String> {
        let groups = plots.iter().map(|(_, s)| s.lines.len().div_ceil(4)).max().unwrap_or(0);
        unsafe {
            gl.enable(glow::BLEND);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            while self.buffers.len() <= plots.len() {
                self.buffers.push(gl.create_buffer()?);
            }
            for ((_, scene), buffer) in plots.iter().zip(&self.buffers[1..]) {
                if !scene.points.is_empty() {
                    gl.bind_buffer(glow::ARRAY_BUFFER, Some(*buffer));
                    gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes(&scene.points), glow::STREAM_DRAW);
                }
            }
            for n in 0..groups.max(1) {
                if groups > 0 {
                    self.cover(gl, plots, n);
                }
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.sheet.frame));
                gl.blend_equation(glow::FUNC_ADD);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                if n == 0 {
                    self.blocks(gl, plots, all);
                }
                self.mix(gl, plots, n);
            }
        }
        Ok(())
    }

    /// Finds out how much of each pixel the lines of group `n` cover.
    unsafe fn cover(&self, gl: &glow::Context, plots: &[(Layer, &Scene)], n: usize) {
        let [size, half_width, slot] = &self.lines.uniforms;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.coverage.frame));
            gl.disable(glow::SCISSOR_TEST);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.enable(glow::SCISSOR_TEST);
            gl.blend_equation(glow::MAX);
            gl.blend_func(glow::ONE, glow::ONE);
            gl.use_program(Some(self.lines.program));
            gl.bind_vertex_array(Some(self.line_vao));
            for ((layer, scene), buffer) in plots.iter().zip(&self.buffers[1..]) {
                let Some(group) = scene.lines.chunks(4).nth(n) else { continue };
                layer.begin(gl, scene.line_height);
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(*buffer));
                gl.uniform_2_f32(size.as_ref(), layer.size[0] as f32, layer.size[1] as f32);
                for (i, line) in group.iter().enumerate() {
                    let segments = line.points.len().saturating_sub(1) as i32;
                    let offset = line.points.start as i32 * 12;
                    let mut channel = [0.0; 4];
                    channel[i] = 1.0;
                    gl.uniform_4_f32_slice(slot.as_ref(), &channel);
                    gl.uniform_1_f32(half_width.as_ref(), line.half_width);
                    gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 12, offset);
                    gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, 12, offset + 12);
                    gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, segments);
                }
            }
        }
    }

    /// Replaces what was in the plots by their blocks.
    unsafe fn blocks(&self, gl: &glow::Context, plots: &[(Layer, &Scene)], all: bool) {
        let [size, radius] = &self.blocks.uniforms;
        unsafe {
            if all {
                gl.disable(glow::SCISSOR_TEST);
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
            gl.enable(glow::SCISSOR_TEST);
            for (layer, scene) in plots {
                if all && scene.blocks.is_empty() {
                    continue;
                }
                layer.begin(gl, layer.size[1]);
                if !all {
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
                if scene.blocks.is_empty() {
                    continue;
                }
                gl.use_program(Some(self.blocks.program));
                gl.uniform_2_f32(size.as_ref(), layer.size[0] as f32, layer.size[1] as f32);
                gl.uniform_1_f32(radius.as_ref(), 4.0);
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.buffers[0]));
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes(&scene.blocks), glow::STREAM_DRAW);
                gl.bind_vertex_array(Some(self.block_vao));
                gl.vertex_attrib_pointer_f32(0, 4, glow::FLOAT, false, 32, 0);
                gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, 32, 16);
                gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, scene.blocks.len() as i32);
            }
        }
    }

    /// Adds the lines of group `n` in their colours.
    unsafe fn mix(&self, gl: &glow::Context, plots: &[(Layer, &Scene)], n: usize) {
        let [coverage, colors] = &self.mix.uniforms;
        unsafe {
            gl.use_program(Some(self.mix.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.coverage.texture));
            gl.uniform_1_i32(coverage.as_ref(), 0);
            gl.bind_vertex_array(Some(self.empty_vao));
            for (layer, scene) in plots {
                let Some(group) = scene.lines.chunks(4).nth(n) else { continue };
                let mut all = [0.0; 16];
                group.iter().zip(all.as_chunks_mut().0).for_each(|(line, color)| *color = line.color);
                layer.begin(gl, scene.line_height);
                gl.uniform_4_f32_slice(colors.as_ref(), &all);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
        }
    }
}

impl Layer {
    /// Draws in this part of the sheet, but not below `height` rows from its top.
    unsafe fn begin(&self, gl: &glow::Context, height: i32) {
        let [w, h] = self.size;
        unsafe {
            gl.viewport(0, self.at, w, h);
            gl.scissor(0, self.at + h - height, w, height);
        }
    }
}

impl Gpu {
    /// Draws the plots, and keeps those whose key is unchanged from the last time.
    pub fn paint(&mut self, painter: &Painter, info: &PaintCallbackInfo, plots: &[Placed]) {
        if self.error.is_none()
            && let Err(e) = unsafe { self.try_paint(painter, info, plots) }
        {
            eprintln!("Plot renderer: {e}");
            self.error = Some(e);
        }
    }

    unsafe fn try_paint(
        &mut self,
        painter: &Painter,
        info: &PaintCallbackInfo,
        plots: &[Placed],
    ) -> Result<(), String> {
        let gl = painter.gl();
        let most = painter.max_texture_side() as i32;
        let mut free = most;
        let seen = |p: &&Placed| {
            let [w, h] = p.scene.size;
            let fits = w > 0 && h > 0 && w <= most && h <= free && info.clip_rect.intersects(p.area);
            free -= if fits { h } else { 0 };
            fits
        };
        let plots: Vec<&Placed> = plots.iter().filter(seen).collect();
        if plots.is_empty() {
            return Ok(());
        }
        unsafe {
            if self.pipeline.is_none() {
                self.pipeline = Some(Pipeline::new(gl)?);
            }
            let pipeline = self.pipeline.as_mut().unwrap();
            let find =
                |layers: &[Layer], p: &Placed| layers.iter().position(|l| l.id == p.id && l.size == p.scene.size);
            if !plots.iter().all(|p| find(&self.layers, p).is_some()) {
                // Starts from an empty sheet.
                self.layers.clear();
                let mut size = [0; 2];
                for p in &plots {
                    let [w, h] = p.scene.size;
                    self.layers.push(Layer { id: p.id, key: 0, size: [w, h], at: size[1] });
                    size = [w.max(size[0]), size[1] + h];
                }
                pipeline.sheet.hold(gl, size)?;
                pipeline.coverage.hold(gl, pipeline.sheet.size)?;
            }
            let places: Vec<usize> = plots.iter().map(|p| find(&self.layers, p).unwrap()).collect();
            let mut changed = Vec::new();
            for (p, i) in plots.iter().zip(&places) {
                let layer = &mut self.layers[*i];
                if layer.key != p.scene.key {
                    layer.key = p.scene.key;
                    changed.push((*layer, &*p.scene));
                }
            }
            if !changed.is_empty() {
                pipeline.render(gl, &changed, changed.len() == self.layers.len())?;
            }

            gl.bind_framebuffer(glow::FRAMEBUFFER, painter.intermediate_fbo());
            let c = info.clip_rect_in_pixels();
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(c.left_px, c.from_bottom_px, c.width_px, c.height_px);
            gl.enable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(pipeline.copy.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(pipeline.sheet.texture));
            let [sheet, shift] = &pipeline.copy.uniforms;
            gl.uniform_1_i32(sheet.as_ref(), 0);
            gl.bind_vertex_array(Some(pipeline.empty_vao));
            for (p, i) in plots.iter().zip(&places) {
                // Not cut to the screen, which would squeeze a plot that is partly scrolled out of it.
                let px = |v: f32| (v * info.pixels_per_point).round() as i32;
                let [w, h] = p.scene.size;
                let (x, y) = (px(p.area.left()), info.screen_size_px[1] as i32 - px(p.area.top()) - h);
                gl.viewport(x, y, w, h);
                gl.uniform_2_i32(shift.as_ref(), -x, self.layers[*i].at - y);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
        }
        Ok(())
    }
}
