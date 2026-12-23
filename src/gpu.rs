//! The plot renderer: anti-aliased lines and rounded blocks in OpenGL.
//!
//! Each line segment is an instanced quad with a distance-to-segment coverage. Segments
//! of one line overlap at every joint, so blending them directly would thicken the edges.
//! Instead, coverage is first collected with `MAX` blending, four lines at a time in the
//! channels of one texture, and then composited in the line colours. The finished plot
//! stays in a texture, so frames that only move the cursor cost a single textured quad.

use eframe::{
    egui::PaintCallbackInfo,
    egui_glow::{Painter, ShaderVersion},
    glow::{self, HasContext},
};
use std::{collections::HashMap, ops::Range};

pub struct Line {
    /// Part of `Scene::points`.
    pub points: Range<usize>,
    /// RGBA, not premultiplied.
    pub color: [f32; 4],
    pub half_width: f32,
    /// Width of the falloff at the edge in pixels; 1 is a crisp line, more a glow.
    pub softness: f32,
}

/// The area below a line, fading out towards the bottom.
pub struct Fill {
    /// Part of `Scene::points`.
    pub points: Range<usize>,
    /// RGBA at the top of the plot, not premultiplied.
    pub color: [f32; 4],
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
    pub fills: Vec<Fill>,
    pub blocks: Vec<Block>,
    /// Corner radius of the plot.
    pub radius: f32,
}

struct Target {
    texture: glow::Texture,
    frame: glow::Framebuffer,
    size: [i32; 2],
}

struct Pipeline {
    lines: glow::Program,
    fills: glow::Program,
    line_vao: glow::VertexArray,
    blocks: glow::Program,
    block_vao: glow::VertexArray,
    mix: glow::Program,
    copy: glow::Program,
    empty_vao: glow::VertexArray,
    buffer: glow::Buffer,
    coverage: Target,
}

struct Layer {
    target: Target,
    key: u64,
    last_used: u64,
}

#[derive(Default)]
pub struct Gpu {
    pipeline: Option<Pipeline>,
    layers: HashMap<u64, Layer>,
    frame: u64,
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
uniform float softness;
uniform vec4 slot;
out vec4 result;
void main() {
    vec2 d = ends.zw - ends.xy;
    vec2 p = pos - ends.xy;
    float h = clamp(dot(p, d) / max(dot(d, d), 1e-6), 0.0, 1.0);
    float c = clamp((half_width + 0.5 - length(p - d * h)) / softness, 0.0, 1.0);
    result = slot * strength * (softness > 1.0 ? c * c : c);
}";

const FILL_VS: &str = "
in vec3 a;
in vec3 b;
uniform vec2 size;
uniform float floor_y;
out float y;
void main() {
    if (a.x > 1e20 || b.x > 1e20) {
        gl_Position = vec4(2.0, 2.0, 0.0, 1.0);
        y = 0.0;
        return;
    }
    vec2 p = (gl_VertexID & 1) == 0 ? a.xy : b.xy;
    y = (gl_VertexID >> 1) == 0 ? p.y : floor_y;
    gl_Position = vec4(p.x / size.x * 2.0 - 1.0, 1.0 - y / size.y * 2.0, 0.0, 1.0);
}";

const FILL_FS: &str = "
in float y;
uniform float floor_y;
uniform vec4 tint;
out vec4 result;
void main() {
    float alpha = tint.a * clamp(1.0 - y / floor_y, 0.0, 1.0);
    result = vec4(tint.rgb * alpha, alpha);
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
uniform sampler2D layer;
uniform vec2 size;
uniform float radius;
in vec2 uv;
out vec4 result;
void main() {
    vec2 q = abs(uv - 0.5) * size - size * 0.5 + radius;
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
    result = texture(layer, uv) * clamp(0.5 - d, 0.0, 1.0);
}";

fn bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: only used with arrays of f32, which have no padding.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), size_of_val(v)) }
}

unsafe fn program(
    gl: &glow::Context,
    header: &str,
    vs: &str,
    fs: &str,
    inputs: &[&str],
) -> Result<glow::Program, String> {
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
        Ok(p)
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

    unsafe fn begin(&self, gl: &glow::Context, size: [i32; 2]) {
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.frame));
            gl.viewport(0, 0, size[0], size[1]);
        }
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
            let buffer = gl.create_buffer()?;
            let vao = |size: i32, stride: i32| -> Result<glow::VertexArray, String> {
                let vao = gl.create_vertex_array()?;
                gl.bind_vertex_array(Some(vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
                for i in 0..2 {
                    gl.enable_vertex_attrib_array(i);
                    gl.vertex_attrib_pointer_f32(i, size, glow::FLOAT, false, stride, i as i32 * size * 4);
                    gl.vertex_attrib_divisor(i, 1);
                }
                Ok(vao)
            };
            Ok(Self {
                lines: program(gl, header, LINE_VS, LINE_FS, &["a", "b"])?,
                fills: program(gl, header, FILL_VS, FILL_FS, &["a", "b"])?,
                line_vao: vao(3, 12)?,
                blocks: program(gl, header, BLOCK_VS, BLOCK_FS, &["rect", "color"])?,
                block_vao: vao(4, 32)?,
                mix: program(gl, header, QUAD_VS, MIX_FS, &[])?,
                copy: program(gl, header, QUAD_VS, COPY_FS, &[])?,
                empty_vao: gl.create_vertex_array()?,
                buffer,
                coverage: Target::new(gl, [16, 16])?,
            })
        }
    }

    unsafe fn render(&mut self, gl: &glow::Context, scene: &Scene, target: &Target) -> Result<(), String> {
        let uniform = |p, name| unsafe { gl.get_uniform_location(p, name) };
        let [w, h] = scene.size;
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.enable(glow::BLEND);
            target.begin(gl, scene.size);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.buffer));

            if !scene.blocks.is_empty() {
                gl.blend_equation(glow::FUNC_ADD);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes(&scene.blocks), glow::STREAM_DRAW);
                gl.use_program(Some(self.blocks));
                gl.uniform_2_f32(uniform(self.blocks, "size").as_ref(), w as f32, h as f32);
                gl.uniform_1_f32(uniform(self.blocks, "radius").as_ref(), 4.0);
                gl.bind_vertex_array(Some(self.block_vao));
                gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, scene.blocks.len() as i32);
            }

            if scene.lines.is_empty() {
                return Ok(());
            }
            if self.coverage.size[0] < w || self.coverage.size[1] < h {
                let size = [w.max(self.coverage.size[0]), h.max(self.coverage.size[1])];
                self.coverage.free(gl);
                self.coverage = Target::new(gl, size)?;
            }
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes(&scene.points), glow::STREAM_DRAW);
            target.begin(gl, scene.size);
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(0, h - scene.line_height, w, scene.line_height);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(self.fills));
            gl.uniform_2_f32(uniform(self.fills, "size").as_ref(), w as f32, h as f32);
            gl.uniform_1_f32(uniform(self.fills, "floor_y").as_ref(), scene.line_height as f32);
            gl.bind_vertex_array(Some(self.line_vao));
            for f in &scene.fills {
                let offset = f.points.start as i32 * 12;
                gl.uniform_4_f32_slice(uniform(self.fills, "tint").as_ref(), &f.color);
                gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 12, offset);
                gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, 12, offset + 12);
                gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, f.points.len().saturating_sub(1) as i32);
            }
            for group in scene.lines.chunks(4) {
                self.coverage.begin(gl, scene.size);
                gl.disable(glow::SCISSOR_TEST);
                gl.clear(glow::COLOR_BUFFER_BIT);
                gl.enable(glow::SCISSOR_TEST);
                gl.scissor(0, h - scene.line_height, w, scene.line_height);
                gl.blend_equation(glow::MAX);
                gl.blend_func(glow::ONE, glow::ONE);
                gl.use_program(Some(self.lines));
                gl.uniform_2_f32(uniform(self.lines, "size").as_ref(), w as f32, h as f32);
                gl.bind_vertex_array(Some(self.line_vao));
                let mut colors = [0.0; 16];
                for (i, line) in group.iter().enumerate() {
                    let segments = line.points.len().saturating_sub(1) as i32;
                    let offset = line.points.start as i32 * 12;
                    let mut slot = [0.0; 4];
                    slot[i] = 1.0;
                    colors[i * 4..][..4].copy_from_slice(&line.color);
                    gl.uniform_4_f32_slice(uniform(self.lines, "slot").as_ref(), &slot);
                    gl.uniform_1_f32(uniform(self.lines, "half_width").as_ref(), line.half_width);
                    gl.uniform_1_f32(uniform(self.lines, "softness").as_ref(), line.softness);
                    gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 12, offset);
                    gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, 12, offset + 12);
                    gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, segments);
                }
                target.begin(gl, scene.size);
                gl.blend_equation(glow::FUNC_ADD);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                gl.use_program(Some(self.mix));
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.coverage.texture));
                gl.uniform_1_i32(uniform(self.mix, "coverage").as_ref(), 0);
                gl.uniform_4_f32_slice(uniform(self.mix, "colors").as_ref(), &colors);
                gl.bind_vertex_array(Some(self.empty_vao));
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            Ok(())
        }
    }
}

impl Gpu {
    /// Draws `scene`, reusing the texture kept under `id` if its key is unchanged.
    pub fn paint(&mut self, painter: &Painter, info: &PaintCallbackInfo, id: u64, scene: &Scene) {
        if self.error.is_none()
            && let Err(e) = unsafe { self.try_paint(painter, info, id, scene) }
        {
            eprintln!("Plot renderer: {e}");
            self.error = Some(e);
        }
    }

    unsafe fn try_paint(
        &mut self,
        painter: &Painter,
        info: &PaintCallbackInfo,
        id: u64,
        scene: &Scene,
    ) -> Result<(), String> {
        let gl = painter.gl();
        let [w, h] = scene.size;
        if w <= 0 || h <= 0 || w.max(h) as usize > painter.max_texture_side() {
            return Ok(());
        }
        unsafe {
            if self.pipeline.is_none() {
                self.pipeline = Some(Pipeline::new(gl)?);
            }
            let pipeline = self.pipeline.as_mut().unwrap();
            self.frame += 1;
            if self.layers.get(&id).is_none_or(|l| l.key != scene.key || l.target.size != scene.size) {
                let layer = match self.layers.remove(&id) {
                    Some(l) if l.target.size == scene.size => l,
                    old => {
                        if let Some(l) = old {
                            l.target.free(gl);
                        }
                        Layer { target: Target::new(gl, scene.size)?, key: 0, last_used: 0 }
                    }
                };
                pipeline.render(gl, scene, &layer.target)?;
                self.layers.insert(id, Layer { key: scene.key, ..layer });
            }
            let now = self.frame;
            let layer = self.layers.get_mut(&id).unwrap();
            layer.last_used = now;

            gl.bind_framebuffer(glow::FRAMEBUFFER, painter.intermediate_fbo());
            let v = info.viewport_in_pixels();
            gl.viewport(v.left_px, v.from_bottom_px, v.width_px, v.height_px);
            let c = info.clip_rect_in_pixels();
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(c.left_px, c.from_bottom_px, c.width_px, c.height_px);
            gl.enable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(pipeline.copy));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(layer.target.texture));
            gl.uniform_1_i32(gl.get_uniform_location(pipeline.copy, "layer").as_ref(), 0);
            gl.uniform_2_f32(gl.get_uniform_location(pipeline.copy, "size").as_ref(), w as f32, h as f32);
            gl.uniform_1_f32(gl.get_uniform_location(pipeline.copy, "radius").as_ref(), scene.radius);
            gl.bind_vertex_array(Some(pipeline.empty_vao));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // Forget plots that have not been on screen for a while.
            self.layers.retain(|_, l| {
                let keep = now - l.last_used < 256;
                if !keep {
                    l.target.free(gl);
                }
                keep
            });
        }
        Ok(())
    }
}
