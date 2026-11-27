//! A small software rasteriser for egui's tessellated meshes.
//!
//! The drop-down draws into a `wl_shm` buffer, so the pixels have to be produced
//! on the CPU: premultiplied ARGB8888, little-endian, in gamma space, blended
//! the way egui's GL backend blends (`ONE, ONE_MINUS_SRC_ALPHA`, colours
//! multiplied in gamma space). Doing that here keeps the panel free of a GL
//! stack, which is what lets it be a layer surface on any compositor.

use egui::epaint::{ClippedPrimitive, Primitive, Vertex};
use egui::{Color32, Pos2, Rect, TextureId};
use std::collections::HashMap;

#[derive(Clone)]
struct Texture {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
}

/// Keeps the textures egui hands over, including partial font-atlas patches.
#[derive(Default)]
pub struct Textures {
    maps: HashMap<TextureId, Texture>,
}

impl Textures {
    pub fn apply(&mut self, delta: &egui::TexturesDelta) {
        for (id, image_delta) in &delta.set {
            let (width, height, source): (usize, usize, Vec<Color32>) = match &image_delta.image {
                egui::ImageData::Color(image) => {
                    (image.width(), image.height(), image.pixels.clone())
                }
                egui::ImageData::Font(image) => (
                    image.width(),
                    image.height(),
                    image.srgba_pixels(None).collect(),
                ),
            };
            let entry = self.maps.entry(*id).or_insert_with(|| Texture {
                width,
                height,
                pixels: vec![Color32::TRANSPARENT; width * height],
            });
            match image_delta.pos {
                None => {
                    entry.width = width;
                    entry.height = height;
                    entry.pixels = source;
                }
                Some([left, top]) => {
                    for row in 0..height {
                        let target_row = top + row;
                        if target_row >= entry.height {
                            break;
                        }
                        for column in 0..width {
                            let target_column = left + column;
                            if target_column >= entry.width {
                                break;
                            }
                            entry.pixels[target_row * entry.width + target_column] =
                                source[row * width + column];
                        }
                    }
                }
            }
        }
        for id in &delta.free {
            self.maps.remove(id);
        }
    }

    pub fn as_srgba(&self, id: TextureId) -> Option<(&[Color32], usize, usize)> {
        self.maps
            .get(&id)
            .map(|texture| (texture.pixels.as_slice(), texture.width, texture.height))
    }
}

/// One frame of premultiplied pixels, laid out the way a
/// `WL_SHM_FORMAT_ARGB8888` little-endian buffer expects them: blue, green,
/// red, alpha in memory.
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
    /// Buffer pixels per egui point: the output's scale factor.
    pub scale: f32,
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; width * height * 4],
            scale: 1.0,
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.pixels = vec![0; width * height * 4];
        }
    }

    pub fn clear(&mut self) {
        self.pixels.fill(0);
    }

    /// Rasterise the frame on one thread.
    pub fn draw(&mut self, primitives: &[ClippedPrimitive], textures: &Textures) {
        let (width, height, scale) = (self.width, self.height, self.scale);
        let mut target = Target {
            pixels: &mut self.pixels,
            width,
            scale,
            y0: 0,
            y1: height,
        };
        target.draw(primitives, textures);
    }

    /// Rasterise the frame in horizontal bands. Every band walks the same
    /// primitive list and clips itself to its rows, so the result is identical
    /// to `draw` and scales with the machine's cores. The panel is a hi-dpi
    /// surface; one core cannot keep a 800×928 buffer at 60 fps.
    pub fn draw_parallel(&mut self, primitives: &[ClippedPrimitive], textures: &Textures, bands: usize) {
        if bands <= 1 || self.height < 64 {
            self.draw(primitives, textures);
            return;
        }
        let (width, height, scale) = (self.width, self.height, self.scale);
        let rows = self.height.div_ceil(bands);
        std::thread::scope(|scope| {
            for (index, chunk) in self.pixels.chunks_mut(rows * width * 4).enumerate() {
                let y0 = index * rows;
                let y1 = (y0 + rows).min(height);
                scope.spawn(move || {
                    let mut target = Target {
                        pixels: chunk,
                        width,
                        scale,
                        y0,
                        y1,
                    };
                    target.draw(primitives, textures);
                });
            }
        });
    }
}

/// A rasteriser restricted to a band of rows, so bands can run in parallel.
struct Target<'a> {
    pixels: &'a mut [u8],
    width: usize,
    scale: f32,
    y0: usize,
    y1: usize,
}

impl Target<'_> {
    fn draw(&mut self, primitives: &[ClippedPrimitive], textures: &Textures) {
        for primitive in primitives {
            match &primitive.primitive {
                Primitive::Mesh(mesh) => {
                    let texture = textures.as_srgba(mesh.texture_id);
                    for triangle in mesh.indices.chunks_exact(3) {
                        let vertices = [
                            &mesh.vertices[triangle[0] as usize],
                            &mesh.vertices[triangle[1] as usize],
                            &mesh.vertices[triangle[2] as usize],
                        ];
                        self.triangle(vertices, texture, primitive.clip_rect);
                    }
                }
                Primitive::Callback(_) => {}
            }
        }
    }

    fn triangle(
        &mut self,
        vertices: [&Vertex; 3],
        texture: Option<(&[Color32], usize, usize)>,
        clip: Rect,
    ) {
        let [a, b, c] = vertices;
        if a.color.a() == 0 && b.color.a() == 0 && c.color.a() == 0 {
            return;
        }
        let scale = self.scale;
        let a_pos = a.pos * scale;
        let b_pos = b.pos * scale;
        let c_pos = c.pos * scale;
        let clip = Rect::from_min_max(clip.min * scale, clip.max * scale);
        let area = edge(a_pos, b_pos, c_pos);
        if area.abs() < 1e-6 {
            return;
        }
        let left = a_pos.x.min(b_pos.x).min(c_pos.x).max(clip.left()).max(0.0);
        let right = a_pos
            .x
            .max(b_pos.x)
            .max(c_pos.x)
            .min(clip.right())
            .min(self.width as f32);
        let top = a_pos
            .y
            .min(b_pos.y)
            .min(c_pos.y)
            .max(clip.top())
            .max(self.y0 as f32);
        let bottom = a_pos
            .y
            .max(b_pos.y)
            .max(c_pos.y)
            .min(clip.bottom())
            .min(self.y1 as f32);
        if right <= left || bottom <= top {
            return;
        }
        let sign = if area > 0.0 { 1.0 } else { -1.0 };
        let inverse = 1.0 / area.abs();
        let start_x = left.floor() as usize;
        let end_x = right.ceil() as usize;
        let start_y = top.floor() as usize;
        let end_y = bottom.ceil() as usize;

        // Each edge is a half-plane in x for a given scanline. Solving the
        // three constraints gives the exact span of the triangle on that row,
        // so the rasteriser never tests pixels outside it.
        let edges = [
            Edge::new(b_pos, c_pos, sign),
            Edge::new(c_pos, a_pos, sign),
            Edge::new(a_pos, b_pos, sign),
        ];
        let uniform = texture.is_none() && a.color == b.color && b.color == c.color;

        for y in start_y..end_y {
            let sample_y = y as f32 + 0.5;
            let mut low = start_x as f32;
            let mut high = end_x as f32;
            let mut empty = false;
            for edge in &edges {
                match edge.span(sample_y) {
                    Some((lo, hi)) => {
                        low = low.max(lo);
                        high = high.min(hi);
                    }
                    None => {
                        empty = true;
                        break;
                    }
                }
            }
            if empty {
                continue;
            }
            let first = low.ceil().max(start_x as f32) as usize;
            let last = high.ceil().min(end_x as f32) as usize;
            if last <= first {
                continue;
            }
            let mut index = (y - self.y0) * self.width + first;
            if uniform {
                let color = [
                    a.color.r() as f32,
                    a.color.g() as f32,
                    a.color.b() as f32,
                    a.color.a() as f32,
                ];
                for _ in first..last {
                    blend(&mut self.pixels[index * 4..index * 4 + 4], color);
                    index += 1;
                }
                continue;
            }
            // Interpolate from the first covered pixel with per-pixel steps.
            let px = first as f32 + 0.5;
            let (mut w0, _) = edges[0].value(px, sample_y);
            let (mut w1, _) = edges[1].value(px, sample_y);
            let (mut w2, _) = edges[2].value(px, sample_y);
            for _ in first..last {
                let w0n = w0 * sign * inverse;
                let w1n = w1 * sign * inverse;
                let w2n = w2 * sign * inverse;
                w0 += edges[0].step_x;
                w1 += edges[1].step_x;
                w2 += edges[2].step_x;
                let mut color = [
                    a.color.r() as f32 * w0n + b.color.r() as f32 * w1n + c.color.r() as f32 * w2n,
                    a.color.g() as f32 * w0n + b.color.g() as f32 * w1n + c.color.g() as f32 * w2n,
                    a.color.b() as f32 * w0n + b.color.b() as f32 * w1n + c.color.b() as f32 * w2n,
                    a.color.a() as f32 * w0n + b.color.a() as f32 * w1n + c.color.a() as f32 * w2n,
                ];
                if let Some((pixels, width, height)) = texture {
                    let u = a.uv.x * w0n + b.uv.x * w1n + c.uv.x * w2n;
                    let v = a.uv.y * w0n + b.uv.y * w1n + c.uv.y * w2n;
                    let texel = sample_texture(pixels, width, height, u, v);
                    color[0] = color[0] * texel[0] / 255.0;
                    color[1] = color[1] * texel[1] / 255.0;
                    color[2] = color[2] * texel[2] / 255.0;
                    color[3] = color[3] * texel[3] / 255.0;
                }
                blend(&mut self.pixels[index * 4..index * 4 + 4], color);
                index += 1;
            }
        }
    }
}

/// One signed half-plane of a triangle, for span rasterisation.
struct Edge {
    /// Value at (0, 0) for the edge's own function.
    origin: f32,
    step_x: f32,
    step_y: f32,
    sign: f32,
}

impl Edge {
    /// The edge from `p` to `q`, oriented by the triangle's winding.
    fn new(p: Pos2, q: Pos2, sign: f32) -> Self {
        // edge(p, q, r) = (q.x - p.x)(r.y - p.y) - (q.y - p.y)(r.x - p.x)
        let step_x = -(q.y - p.y);
        let step_y = q.x - p.x;
        Self {
            origin: step_x * (0.0 - p.x) + step_y * (0.0 - p.y),
            step_x,
            step_y,
            sign,
        }
    }

    /// The edge value and its x step (the step is constant).
    #[inline]
    fn value(&self, x: f32, y: f32) -> (f32, f32) {
        (self.origin + self.step_x * x + self.step_y * y, self.step_x)
    }

    /// The x interval where this edge is inside, on one scanline.
    fn span(&self, y: f32) -> Option<(f32, f32)> {
        let value = self.origin + self.step_y * y;
        let step = self.sign * self.step_x;
        if step.abs() < 1e-6 {
            // Parallel to the scanline: either the whole row is inside or none.
            return (self.sign * value >= 0.0).then_some((f32::MIN, f32::MAX));
        }
        let boundary = -value / self.step_x;
        if step > 0.0 {
            Some((boundary, f32::MAX))
        } else {
            Some((f32::MIN, boundary))
        }
    }
}

#[inline]
fn edge(a: Pos2, b: Pos2, c: Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

#[inline]
fn sample_texture(pixels: &[Color32], width: usize, height: usize, u: f32, v: f32) -> [f32; 4] {
    if width == 0 || height == 0 {
        return [255.0; 4];
    }
    // Clamp the sample point, not just the texel indices: egui points solid
    // shapes at UV 0,0, which is the white texel the atlas reserves, and
    // GL_CLAMP_TO_EDGE there returns that texel alone rather than blending it
    // with its neighbour.
    let x = (u * width as f32 - 0.5).clamp(0.0, width as f32 - 1.0);
    let y = (v * height as f32 - 0.5).clamp(0.0, height as f32 - 1.0);
    let x0 = x.floor();
    let y0 = y.floor();
    let fx = x - x0;
    let fy = y - y0;
    let x0 = x0 as usize;
    let y0 = y0 as usize;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let p00 = pixels[y0 * width + x0];
    let p10 = pixels[y0 * width + x1];
    let p01 = pixels[y1 * width + x0];
    let p11 = pixels[y1 * width + x1];
    let left = [
        p00.r() as f32,
        p00.g() as f32,
        p00.b() as f32,
        p00.a() as f32,
    ];
    let right = [
        p10.r() as f32,
        p10.g() as f32,
        p10.b() as f32,
        p10.a() as f32,
    ];
    let lower_left = [
        p01.r() as f32,
        p01.g() as f32,
        p01.b() as f32,
        p01.a() as f32,
    ];
    let lower_right = [
        p11.r() as f32,
        p11.g() as f32,
        p11.b() as f32,
        p11.a() as f32,
    ];
    let mut out = [0.0f32; 4];
    for channel in 0..4 {
        let top = left[channel] * (1.0 - fx) + right[channel] * fx;
        let bottom = lower_left[channel] * (1.0 - fx) + lower_right[channel] * fx;
        out[channel] = top * (1.0 - fy) + bottom * fy;
    }
    out

}

#[inline]
fn blend(destination: &mut [u8], source: [f32; 4]) {
    let alpha = source[3];
    if alpha <= 0.0 {
        return;
    }
    if alpha >= 254.5 {
        destination[2] = source[0].clamp(0.0, 255.0) as u8;
        destination[1] = source[1].clamp(0.0, 255.0) as u8;
        destination[0] = source[2].clamp(0.0, 255.0) as u8;
        destination[3] = 255;
        return;
    }
    let keep = 1.0 - alpha / 255.0;
    // `ARGB8888` as a little-endian word stores blue first.
    const ORDER: [usize; 4] = [2, 1, 0, 3];
    for channel in 0..4 {
        let target = ORDER[channel];
        let value = source[channel] + destination[target] as f32 * keep;
        destination[target] = value.clamp(0.0, 255.0) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{Mesh, Vertex};
    use egui::{Color32, pos2, vec2};

    fn quad(color: Color32, texture: TextureId) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        mesh.texture_id = texture;
        mesh.vertices = vec![
            Vertex { pos: pos2(0.0, 0.0), uv: pos2(0.0, 0.0), color },
            Vertex { pos: pos2(8.0, 0.0), uv: pos2(1.0, 0.0), color },
            Vertex { pos: pos2(8.0, 8.0), uv: pos2(1.0, 1.0), color },
            Vertex { pos: pos2(0.0, 8.0), uv: pos2(0.0, 1.0), color },
        ];
        mesh.indices = vec![0, 1, 2, 0, 2, 3];
        ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }
    }

    #[test]
    fn an_opaque_quad_fills_its_rectangle() {
        let mut canvas = Canvas::new(16, 16);
        let textures = Textures::default();
        canvas.draw(
            &[quad(Color32::from_rgb(0xF1, 0x7B, 0x33), TextureId::Managed(0))],
            &textures,
        );
        let pixel = &canvas.pixels[(4 * 16 + 4) * 4..(4 * 16 + 4) * 4 + 4];
        // Blue first: the buffer is ARGB8888, little-endian.
        assert_eq!(pixel, &[0x33, 0x7B, 0xF1, 0xFF]);
        let outside = &canvas.pixels[(12 * 16 + 12) * 4..(12 * 16 + 12) * 4 + 4];
        assert_eq!(outside, &[0, 0, 0, 0]);
    }

    #[test]
    fn a_transparent_quad_leaves_the_buffer_alone() {
        let mut canvas = Canvas::new(16, 16);
        canvas.pixels.fill(7);
        let textures = Textures::default();
        canvas.draw(&[quad(Color32::TRANSPARENT, TextureId::Managed(0))], &textures);
        assert!(canvas.pixels.iter().all(|byte| *byte == 7));
    }

    #[test]
    fn the_clip_rect_is_respected() {
        let mut canvas = Canvas::new(16, 16);
        let textures = Textures::default();
        let mut primitive = quad(Color32::WHITE, TextureId::Managed(0));
        primitive.clip_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(4.0, 4.0));
        canvas.draw(&[primitive], &textures);
        let inside = &canvas.pixels[(1 * 16 + 1) * 4..(1 * 16 + 1) * 4 + 4];
        assert_eq!(inside, &[255, 255, 255, 255]);
        let outside = &canvas.pixels[(6 * 16 + 6) * 4..(6 * 16 + 6) * 4 + 4];
        assert_eq!(outside, &[0, 0, 0, 0]);
    }
}

