//! GPU rendering backend using wgpu.
//!
//! When the `gpu` feature is enabled, this module provides `run_gpu()` which
//! replaces the softbuffer CPU blitting path with wgpu surface rendering.
//!
//! Architecture:
//!   - The page frame (from ferrox-render/tiny-skia) is uploaded as a wgpu texture each frame
//!   - A fullscreen-quad pipeline blits that texture to the window surface
//!   - egui chrome is rendered on top via egui-wgpu

use crate::*;
use std::sync::Arc;
use wgpu::util::DeviceExt;

// ── Fullscreen quad shader (WGSL) ────────────────────────────────────────────

const BLIT_SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOutput {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    var uv = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0),
    );
    var out: VertexOutput;
    out.position = vec4<f32>(pos[idx], 0.0, 1.0);
    out.uv = uv[idx];
    return out;
}

struct BlitParams {
    viewport: vec4<f32>,
    window_size: vec4<f32>,
};

@group(0) @binding(0) var page_texture: texture_2d<f32>;
@group(0) @binding(1) var page_sampler: sampler;
@group(0) @binding(2) var<uniform> params: BlitParams;

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let pixel = in.uv * params.window_size.xy;
    let chrome_h = params.viewport.y;
    let scroll_y = params.window_size.z;

    if pixel.y < chrome_h {
        return vec4<f32>(0.933, 0.933, 0.933, 1.0);
    }

    let page_x = pixel.x;
    let page_y = pixel.y - chrome_h + scroll_y;
    let src_w = params.viewport.z;
    let src_h = params.viewport.w;

    if page_x >= src_w || page_y >= src_h || page_x < 0.0 || page_y < 0.0 {
        return vec4<f32>(0.933, 0.933, 0.933, 1.0);
    }

    let tc = vec2<f32>(page_x / src_w, page_y / src_h);
    return textureSample(page_texture, page_sampler, tc);
}
"#;

// ── Uniform buffer layout ────────────────────────────────────────────────────

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct BlitParams {
    viewport:    [f32; 4],
    window_size: [f32; 4],
}

// ── GPU state ────────────────────────────────────────────────────────────────

struct GpuState {
    #[allow(dead_code)]
    window:       Arc<winit::window::Window>,
    device:       wgpu::Device,
    queue:        wgpu::Queue,
    surface:      wgpu::Surface<'static>,
    surface_cfg:  wgpu::SurfaceConfiguration,
    pipeline:     wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler:      wgpu::Sampler,
    uniform_buf:  wgpu::Buffer,
    page_texture: Option<wgpu::Texture>,
    page_view:    Option<wgpu::TextureView>,
    page_bind_group: Option<wgpu::BindGroup>,
    page_w:       u32,
    page_h:       u32,
}

impl GpuState {
    fn new(window: Arc<winit::window::Window>) -> Self {
        let size = window.inner_size();

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..Default::default()
        });

        // Safety: the window Arc is stored in GpuState, keeping it alive for the surface lifetime
        let surface = instance.create_surface(window.clone()).expect("wgpu surface");

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .expect("wgpu adapter");

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("ferrox"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
            },
            None,
        ))
        .expect("wgpu device");

        let surface_caps = surface.get_capabilities(&adapter);
        let format = surface_caps.formats.iter()
            .find(|f| f.is_srgb())
            .copied()
            .unwrap_or(surface_caps.formats[0]);

        let surface_cfg = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: surface_caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &surface_cfg);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit_shader"),
            source: wgpu::ShaderSource::Wgsl(BLIT_SHADER.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blit_pl"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blit_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("blit_uniform"),
            contents: bytemuck::bytes_of(&BlitParams {
                viewport: [0.0, CHROME_H as f32, VIEWPORT_W as f32, VIEWPORT_H as f32],
                window_size: [VIEWPORT_W as f32, VIEWPORT_H as f32, 0.0, 0.0],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        Self {
            window, device, queue, surface, surface_cfg, pipeline, bind_group_layout,
            sampler, uniform_buf,
            page_texture: None, page_view: None, page_bind_group: None,
            page_w: 0, page_h: 0,
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 { return; }
        self.surface_cfg.width = width;
        self.surface_cfg.height = height;
        self.surface.configure(&self.device, &self.surface_cfg);
    }

    fn upload_frame(&mut self, frame: &ferrox_render::Frame) {
        let fw = frame.width;
        let fh = frame.height;

        if self.page_w != fw || self.page_h != fh || self.page_texture.is_none() {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("page_tex"),
                size: wgpu::Extent3d { width: fw, height: fh, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blit_bg"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: self.uniform_buf.as_entire_binding() },
                ],
            });
            self.page_texture = Some(tex);
            self.page_view = Some(view);
            self.page_bind_group = Some(bind_group);
            self.page_w = fw;
            self.page_h = fh;
        }

        if let Some(tex) = &self.page_texture {
            self.queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.pixels,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * fw),
                    rows_per_image: Some(fh),
                },
                wgpu::Extent3d { width: fw, height: fh, depth_or_array_layers: 1 },
            );
        }
    }

    fn render(
        &mut self,
        win_w: u32,
        win_h: u32,
        scroll_y: f32,
        egui_renderer: &mut egui_wgpu::Renderer,
        egui_paint_jobs: &[egui::ClippedPrimitive],
        egui_textures_delta: &egui::TexturesDelta,
        screen_descriptor: &egui_wgpu::ScreenDescriptor,
    ) {
        let params = BlitParams {
            viewport: [0.0, CHROME_H as f32, self.page_w as f32, self.page_h as f32],
            window_size: [win_w as f32, win_h as f32, scroll_y, 0.0],
        };
        self.queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&params));

        for (id, delta) in &egui_textures_delta.set {
            egui_renderer.update_texture(&self.device, &self.queue, *id, delta);
        }

        let output = match self.surface.get_current_texture() {
            Ok(t) => t,
            Err(wgpu::SurfaceError::Outdated) => { return; }
            Err(e) => { tracing::warn!("wgpu surface error: {e}"); return; }
        };
        let view = output.texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame_encoder"),
        });

        // Pass 1: blit page texture
        if let Some(bg) = &self.page_bind_group {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blit_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.933, g: 0.933, b: 0.933, a: 1.0 }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..3, 0..1);
        }

        // Pass 2: egui overlay
        egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            egui_paint_jobs,
            screen_descriptor,
        );
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            egui_renderer.render(&mut pass, egui_paint_jobs, screen_descriptor);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        output.present();

        for id in &egui_textures_delta.free {
            egui_renderer.free_texture(id);
        }
    }
}

// ── Public entry point ───────────────────────────────────────────────────────

pub fn run_gpu() -> anyhow::Result<()> {
    let event_loop = EventLoop::new()?;

    let window = Arc::new(
        WindowBuilder::new()
            .with_title("ferrox")
            .with_inner_size(winit::dpi::LogicalSize::new(VIEWPORT_W, VIEWPORT_H))
            .build(&event_loop)?,
    );

    let mut gpu = GpuState::new(window.clone());

    let egui_ctx = egui::Context::default();
    let mut egui_state = egui_winit::State::new(
        egui_ctx.clone(),
        egui::ViewportId::ROOT,
        &*window,
        None,
        None,
    );

    let mut egui_renderer = egui_wgpu::Renderer::new(
        &gpu.device,
        gpu.surface_cfg.format,
        None, // depth format
        1,    // sample count
    );

    let mut state = BrowserState::new()?;

    event_loop.run(move |event, elwt| {
        elwt.set_control_flow(ControlFlow::Poll);

        match event {
            Event::WindowEvent { event: ref wev, .. } => {
                let resp = egui_state.on_window_event(&window, wev);
                if resp.repaint { window.request_redraw(); }

                match wev {
                    WindowEvent::CloseRequested => { elwt.exit(); }
                    WindowEvent::ModifiersChanged(mods) => {
                        state.alt_held  = mods.state().alt_key();
                        state.ctrl_held = mods.state().control_key();
                    }
                    WindowEvent::KeyboardInput { event: key_event, .. } => {
                        if key_event.state == ElementState::Pressed {
                            match &key_event.logical_key {
                                Key::Named(NamedKey::Escape) => { elwt.exit(); }
                                Key::Named(NamedKey::ArrowLeft) if state.alt_held => {
                                    state.go_back();
                                    window.request_redraw();
                                }
                                Key::Named(NamedKey::ArrowRight) if state.alt_held => {
                                    state.go_forward();
                                    window.request_redraw();
                                }
                                Key::Character(c) if state.ctrl_held => {
                                    match c.as_str() {
                                        "l" | "L" => {
                                            state.tab_mut().focus_address_bar = true;
                                            window.request_redraw();
                                        }
                                        "r" | "R" => {
                                            state.reload();
                                            window.request_redraw();
                                        }
                                        "t" | "T" => {
                                            state.new_tab();
                                            window.request_redraw();
                                        }
                                        "w" | "W" => {
                                            state.close_tab();
                                            window.request_redraw();
                                        }
                                        _ => {}
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    WindowEvent::Resized(new_size) => {
                        gpu.resize(new_size.width, new_size.height);
                        window.request_redraw();
                    }
                    WindowEvent::CursorMoved { position, .. } => {
                        state.mouse_x = position.x as f32;
                        state.mouse_y = position.y as f32;
                        let page_y = state.mouse_y - CHROME_H as f32 + state.tab().scroll_y;
                        let mx = state.mouse_x;
                        let hovering_link = state.tab().links.iter().any(|lr| {
                            mx >= lr.x && mx <= lr.x + lr.w
                                && page_y >= lr.y && page_y <= lr.y + lr.h
                        });
                        let hovering_widget = state.tab().widgets.iter().any(|w| {
                            let wy = w.y - state.tab().scroll_y + CHROME_H as f32;
                            mx >= w.x && mx <= w.x + w.w
                                && state.mouse_y >= wy && state.mouse_y <= wy + w.h
                                && (w.kind == FormWidgetKind::Button || w.kind == FormWidgetKind::SubmitButton)
                        });
                        window.set_cursor_icon(
                            if hovering_link || hovering_widget { CursorIcon::Pointer }
                            else { CursorIcon::Default }
                        );
                    }
                    WindowEvent::MouseInput { state: btn_state, button, .. } => {
                        if *btn_state == ElementState::Released && *button == MouseButton::Left && !resp.consumed {
                            let page_y = state.mouse_y - CHROME_H as f32 + state.tab().scroll_y;
                            let mx = state.mouse_x;
                            let target = state.tab().links.iter().find(|lr| {
                                mx >= lr.x && mx <= lr.x + lr.w
                                    && page_y >= lr.y && page_y <= lr.y + lr.h
                            }).map(|lr| lr.href.clone());
                            if let Some(url) = target {
                                state.tab_mut().url_input = url.clone();
                                state.navigate_push(url);
                                window.request_redraw();
                            }
                        }
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        if !resp.consumed {
                            let lines = match delta {
                                MouseScrollDelta::LineDelta(_, y)  => *y * 40.0,
                                MouseScrollDelta::PixelDelta(pos)  => pos.y as f32,
                            };
                            let max_scroll = state.tab().frame.as_ref()
                                .map(|f| (f.height as f32 - (window.inner_size().height as f32 - CHROME_H as f32)).max(0.0))
                                .unwrap_or(0.0);
                            let cur = state.tab().scroll_y;
                            state.tab_mut().scroll_y = (cur - lines).clamp(0.0, max_scroll);
                            window.request_redraw();
                        }
                    }
                    WindowEvent::RedrawRequested => {
                        state.poll();

                        let title = &state.tab().page_title;
                        if title.is_empty() {
                            window.set_title("ferrox");
                        } else {
                            window.set_title(&format!("{title} — ferrox"));
                        }

                        if let Some((data, w, h)) = &state.tab().favicon {
                            if let Ok(icon) = winit::window::Icon::from_rgba(data.clone(), *w, *h) {
                                window.set_window_icon(Some(icon));
                            }
                        } else {
                            window.set_window_icon(None);
                        }

                        let size  = window.inner_size();
                        let win_w = size.width.max(1);
                        let win_h = size.height.max(1);

                        if let Some(frame) = &state.tab().frame {
                            gpu.upload_frame(frame);
                        }

                        let raw_input   = egui_state.take_egui_input(&window);
                        let full_output = egui_ctx.run(raw_input, |ctx| {
                            draw_chrome(ctx, &mut state);
                            draw_page_widgets(ctx, &mut state);
                        });
                        egui_state.handle_platform_output(&window, full_output.platform_output);

                        let clipped = egui_ctx.tessellate(
                            full_output.shapes,
                            full_output.pixels_per_point,
                        );

                        let screen_descriptor = egui_wgpu::ScreenDescriptor {
                            size_in_pixels: [win_w, win_h],
                            pixels_per_point: full_output.pixels_per_point,
                        };

                        gpu.render(
                            win_w,
                            win_h,
                            state.tab().scroll_y,
                            &mut egui_renderer,
                            &clipped,
                            &full_output.textures_delta,
                            &screen_descriptor,
                        );
                    }
                    _ => {}
                }
            }

            Event::AboutToWait => {
                window.request_redraw();
            }

            _ => {}
        }
    })?;

    Ok(())
}
