//! What egui wants to have on the screen, as triangles for the graphics card.
//!
//! `Context::tessellate` makes two new lists for each part of a page, and most
//! pages have dozens of parts. Here they share two lists, which stay for the
//! next page. That takes a third less time, and the card gets each of them in
//! one piece.

use egui::emath::TSTransform;
use egui::epaint::{ClippedShape, Primitive, Tessellator};
use egui::{Context, Mesh, Rect, Shape, TextureId};

/// Triangles that follow each other and have the same picture and edges.
pub struct Part {
    /// Left, top, right and bottom, in pixels. Nothing is drawn beyond them.
    pub clip: [u32; 4],
    pub picture: TextureId,
    /// How many corners they have, three for each of them.
    pub count: usize,
}

#[derive(Default)]
pub struct Frame {
    /// Of the window, in pixels.
    pub size: [u32; 2],
    pub pixels_per_point: f32,
    /// All parts, one after the other.
    pub mesh: Mesh,
    pub parts: Vec<Part>,
}

impl Frame {
    /// Begin again with the next page.
    pub fn fill(&mut self, ctx: &Context, shapes: Vec<ClippedShape>) {
        // `Mesh::clear` would give the memory back.
        self.mesh.vertices.clear();
        self.mesh.indices.clear();
        self.parts.clear();
        let options = ctx.options(|options| options.tessellation_options);
        let letters = ctx.fonts(|fonts| fonts.font_image_resolution());
        let mut pen = Tessellator::new(self.pixels_per_point, options, letters, Vec::new());
        for shape in shapes {
            self.add(ctx, &mut pen, shape);
        }
    }

    /// What the shader has to multiply a place in the window with.
    pub fn scale(&self) -> [f32; 2] {
        self.size
            .map(|side| 2.0 * self.pixels_per_point / side as f32)
    }

    fn add(&mut self, ctx: &Context, pen: &mut Tessellator, shape: ClippedShape) {
        let transform = shape.transform_after_tessellation;
        let clip = self.pixels(shape.clip_rect);
        let [left, top, right, bottom] = clip;
        if left >= right || top >= bottom || !transform.is_valid() {
            return;
        }
        if let Shape::Vec(shapes) = shape.shape {
            for one in shapes {
                self.add(
                    ctx,
                    pen,
                    ClippedShape {
                        shape: one,
                        ..shape
                    },
                );
            }
            return;
        }
        let picture = shape.shape.texture_id();
        let (corners, before) = (self.mesh.vertices.len(), self.mesh.indices.len());
        // This is only about what comes next.
        self.mesh.texture_id = picture;
        match shape.shape {
            // Only programs that draw with OpenGL themselves have one.
            Shape::Callback(_) => {}
            // egui has pictures of small ones, and does not say where.
            Shape::Circle(_) => {
                for part in ctx.tessellate(vec![shape], self.pixels_per_point) {
                    if let Primitive::Mesh(mesh) = &part.primitive {
                        self.mesh.append_ref(mesh);
                    }
                }
            }
            one => {
                pen.set_clip_rect(transform.inverse() * shape.clip_rect);
                pen.tessellate_shape(one, &mut self.mesh);
                if transform != TSTransform::IDENTITY {
                    for corner in &mut self.mesh.vertices[corners..] {
                        corner.pos = transform * corner.pos;
                    }
                }
            }
        }
        let count = self.mesh.indices.len() - before;
        match self.parts.last_mut() {
            _ if count == 0 => {}
            Some(last) if last.clip == clip && last.picture == picture => last.count += count,
            _ => self.parts.push(Part {
                clip,
                picture,
                count,
            }),
        }
    }

    fn pixels(&self, clip: Rect) -> [u32; 4] {
        let [width, height] = self.size.map(|side| side as f32);
        [
            (clip.min.x, width),
            (clip.min.y, height),
            (clip.max.x, width),
            (clip.max.y, height),
        ]
        .map(|(at, most)| (at * self.pixels_per_point).round().clamp(0.0, most) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{CircleShape, CubicBezierShape, PathShape, Vertex};
    use egui::{Color32, CornerRadius, Pos2, RawInput, Stroke, pos2, vec2};
    use std::sync::Arc;

    const RED: Color32 = Color32::RED;
    const EVERYWHERE: Rect = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));

    fn square(at: f32, side: f32) -> Rect {
        Rect::from_min_size(pos2(at, at), vec2(side, side))
    }

    /// One of each kind, and some that are out of sight.
    fn page(ui: &egui::Ui, picture: TextureId) {
        let paint = ui.painter();
        let line = Stroke::new(2.0, Color32::BLUE);
        let image = Shape::image(picture, square(20.0, 40.0), EVERYWHERE, Color32::WHITE);
        let round = egui::epaint::RectShape::filled(square(50.0, 40.0), CornerRadius::same(6), RED);
        let round = Shape::from(round.with_texture(picture, EVERYWHERE));
        let mut triangle = Mesh::with_texture(picture);
        triangle.add_rect_with_uv(square(5.0, 9.0), EVERYWHERE, RED);
        let corners = vec![pos2(5.0, 5.0), pos2(90.0, 9.0), pos2(40.0, 70.0)];
        let curve = [(5.0, 5.0), (20.0, 90.0), (60.0, 9.0), (90.0, 90.0)].map(Pos2::from);
        let shadow = egui::Shadow {
            offset: [2, 3],
            blur: 9,
            spread: 1,
            color: Color32::from_black_alpha(90),
        };
        paint.rect_filled(square(0.0, 99.0), 0.0, Color32::from_gray(20));
        paint.text(
            pos2(4.0, 4.0),
            egui::Align2::LEFT_TOP,
            "Olá, você",
            Default::default(),
            RED,
        );
        paint.add(Shape::Vec(vec![
            shadow
                .as_shape(square(10.0, 50.0), CornerRadius::same(4))
                .into(),
            Shape::Noop,
            image.clone(),
            Shape::Vec(vec![
                round,
                image,
                Shape::circle_filled(pos2(30.0, 30.0), 3.0, RED),
            ]),
            Shape::rect_filled(square(30.0, 9.0), CornerRadius::same(3), RED),
        ]));
        for radius in [0.4, 2.0, 7.0, 40.0] {
            paint.circle(pos2(50.0, 50.0), radius, RED, line);
        }
        paint.add(CircleShape::stroke(pos2(20.0, 80.0), 5.0, line));
        paint.line_segment([pos2(3.0, 90.0), pos2(80.0, 91.0)], line);
        paint.add(PathShape::convex_polygon(corners.clone(), RED, line));
        paint.add(PathShape::closed_line(corners, line));
        paint.add(CubicBezierShape::from_points_stroke(curve, true, RED, line));
        paint.add(egui::PaintCallback {
            rect: square(0.0, 50.0),
            callback: Arc::new(()),
        });
        paint.add(Shape::mesh(triangle));
        for clip in [
            square(40.3, 20.0),
            square(200.0, 9.0),
            square(-20.0, 9.0),
            square(9.0, 0.0),
        ] {
            let paint = paint.with_clip_rect(clip);
            paint.rect_filled(square(0.0, 300.0), 5.0, RED);
            paint.circle_filled(clip.center(), 4.0, Color32::GREEN);
        }
    }

    type Triangle = ([u32; 4], TextureId, [Vertex; 3]);

    fn triangles(clip: [u32; 4], picture: TextureId, mesh: &Mesh, order: &[u32]) -> Vec<Triangle> {
        let corner = |at: &u32| mesh.vertices[*at as usize];
        let of = |three: &[u32; 3]| (clip, picture, three.each_ref().map(corner));
        order.as_chunks().0.iter().map(of).collect()
    }

    #[test]
    fn a_frame_has_the_triangles_that_egui_makes() {
        let ctx = Context::default();
        crate::theme::apply(&ctx);
        let picture = TextureId::Managed(7);
        let mut frame = Frame {
            size: [200, 150],
            pixels_per_point: 1.5,
            ..Default::default()
        };
        for moved in [TSTransform::IDENTITY, TSTransform::new(vec2(3.0, 4.0), 1.3)] {
            let input = || RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(200.0, 150.0) / 1.5)),
                ..Default::default()
            };
            ctx.set_pixels_per_point(frame.pixels_per_point);
            // The size of a point only counts from the next frame on.
            ctx.run_ui(input(), |_| {}).textures_delta.clear();
            let mut output = ctx.run_ui(input(), |ui| {
                ui.ctx().set_transform_layer(ui.layer_id(), moved);
                page(ui, picture);
            });
            output.textures_delta.clear();
            assert_eq!(output.pixels_per_point, frame.pixels_per_point);

            let mut wanted = Vec::new();
            for part in ctx.tessellate(output.shapes.clone(), output.pixels_per_point) {
                let clip = frame.pixels(part.clip_rect);
                let is_seen = clip[0] < clip[2] && clip[1] < clip[3];
                if let (true, Primitive::Mesh(mesh)) = (is_seen, &part.primitive) {
                    wanted.extend(triangles(clip, mesh.texture_id, mesh, &mesh.indices));
                }
            }
            let mut memory = Vec::new();
            for shapes in [output.shapes.clone(), output.shapes] {
                frame.fill(&ctx, shapes);
                memory.push((frame.mesh.vertices.as_ptr(), frame.mesh.indices.as_ptr()));
            }
            assert_eq!(memory[0], memory[1], "it stays for the next page");
            let (mut made, mut rest) = (Vec::new(), &*frame.mesh.indices);
            for part in &frame.parts {
                let (order, after) = rest.split_at(part.count);
                made.extend(triangles(part.clip, part.picture, &frame.mesh, order));
                rest = after;
            }
            assert!(rest.is_empty() && made.len() > 500, "{}", made.len());
            assert!(made == wanted, "{moved:?}");
            let is_other =
                |two: &[Part]| (two[0].clip, two[0].picture) != (two[1].clip, two[1].picture);
            assert!(frame.parts.windows(2).all(is_other));
        }
    }
}
