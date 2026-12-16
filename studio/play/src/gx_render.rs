//! Render-thread side of graphics: draws [`Frame`]s from the game thread with
//! wgpu, using TEV-generated shaders cached by shader key + pixel-op state.

use crate::gx_host::{DrawCmd, Frame, Texture};
use gcrecomp_gx::tev;
use std::collections::HashMap;
use std::sync::Arc;

/// EFB size in GameCube pixels (640x528 is the hardware maximum).
const EFB_W: u32 = 640;
const EFB_H: u32 = 528;

/// Scales the XFB copy region of the EFB texture to the whole window.
/// Debug/remote control: save the next presented frame to this PNG path.
pub static SHOT_REQUEST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

const BLIT_WGSL: &str = r#"
struct Rect { rect: vec4<f32> }
@group(0) @binding(0) var efb: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var<uniform> r: Rect;
struct VO { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs(@builtin(vertex_index) i: u32) -> VO {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VO;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = r.rect.xy + vec2<f32>(p.x, 1.0 - p.y) * r.rect.zw;
    return o;
}
@fragment fn fs(v: VO) -> @location(0) vec4<f32> {
    return vec4<f32>(textureSample(efb, smp, v.uv).rgb, 1.0);
}
"#;
/// EFB copy to texture: samples the copy rectangle of the EFB and converts it
/// to what the game's texture decoder would see for the copy format (Dolphin
/// EFBCopyFormat numbering; intensity = YUV luma as the hardware computes it).
const COPY_WGSL: &str = r#"
struct P { rect: vec4<f32>, mode: vec4<u32> }
@group(0) @binding(0) var efb: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var<uniform> p: P;
struct VO { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs(@builtin(vertex_index) i: u32) -> VO {
    let q = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VO;
    o.pos = vec4<f32>(q * 2.0 - 1.0, 0.0, 1.0);
    o.uv = p.rect.xy + vec2<f32>(q.x, 1.0 - q.y) * p.rect.zw;
    return o;
}
@fragment fn fs(v: VO) -> @location(0) vec4<f32> {
    var c = textureSample(efb, smp, v.uv);
    if (p.mode.z == 0u) { c.a = 1.0; }
    let f = p.mode.x;
    if (p.mode.y != 0u && (f <= 3u || f == 8u)) {
        let i = clamp(dot(c.rgb, vec3<f32>(0.257, 0.504, 0.098)) + 16.0 / 255.0, 0.0, 1.0);
        if (f == 2u || f == 3u) { return vec4<f32>(i, i, i, c.a); }
        return vec4<f32>(i, i, i, i);
    }
    switch f {
        case 0u, 1u, 8u: { return vec4<f32>(c.r, c.r, c.r, c.r); }
        case 2u, 3u: { return vec4<f32>(c.r, c.r, c.r, c.a); }
        case 4u: { return vec4<f32>(c.rgb, 1.0); }
        case 7u: { return vec4<f32>(c.a, c.a, c.a, c.a); }
        case 9u: { return vec4<f32>(c.g, c.g, c.g, c.g); }
        case 10u: { return vec4<f32>(c.b, c.b, c.b, c.b); }
        case 11u: { return vec4<f32>(c.g, c.g, c.g, c.r); }
        case 12u: { return vec4<f32>(c.b, c.b, c.b, c.g); }
        default: { return c; }
    }
}
"#;

/// EFB clear after a copy: a full-target triangle (scissored to the copy
/// rectangle) at the clear depth, written through the PE update masks.
const CLEAR_WGSL: &str = r#"
struct C { color: vec4<f32>, depth: vec4<f32> }
@group(0) @binding(0) var<uniform> c: C;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let q = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(q * 2.0 - 1.0, c.depth.x, 1.0);
}
@fragment fn fs() -> @location(0) vec4<f32> { return c.color; }
"#;

/// A GPU-side EFB copy, bound wherever the game samples its destination.
struct CopyTex {
    tex: wgpu::Texture,
    view: Arc<wgpu::TextureView>,
    size: (u32, u32),
    /// Changes whenever `view` is replaced (keys cached bind groups).
    gen: u64,
}

/// A draw with its GPU resources, ready for a render pass.
struct Prepared {
    pipeline: Arc<wgpu::RenderPipeline>,
    uniform_offset: u32,
    textures: Arc<wgpu::BindGroup>,
    first: u32,
    count: u32,
    viewport: [f32; 6],
    scissor: [u32; 4],
}

/// clip(4) + color0(4) + color1(4) + tex0..7(3 each) floats.
const VERTEX_FLOATS: usize = 4 + 4 + 4 + 8 * 3;

pub struct GxRenderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    depth: wgpu::TextureView,
    /// Offscreen EFB at `efb_scale`x resolution; frames are drawn here in EFB
    /// coordinates, then the XFB copy region is blitted to the window.
    efb: wgpu::TextureView,
    efb_scale: f32,
    /// MSAA sample count for EFB rendering (1 = off). With MSAA the frame is
    /// drawn into `efb_msaa` and resolved into `efb`.
    msaa: u32,
    efb_msaa: Option<wgpu::TextureView>,
    blit_layout: wgpu::BindGroupLayout,
    blit_pipeline: wgpu::RenderPipeline,
    blit_sampler: wgpu::Sampler,
    uniform_layout: wgpu::BindGroupLayout,
    texture_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<(u64, u64), Arc<wgpu::RenderPipeline>>,
    textures: HashMap<u64, Arc<wgpu::TextureView>>,
    samplers: HashMap<(u32, u32, bool, bool), Arc<wgpu::Sampler>>,
    blank: Arc<wgpu::TextureView>,
    /// Texture bind groups keyed by the bound textures + samplers; a level frame
    /// has thousands of draws over a few hundred distinct combinations.
    texture_groups: HashMap<u64, Arc<wgpu::BindGroup>>,
    copy_layout: wgpu::BindGroupLayout,
    copy_pipeline: wgpu::RenderPipeline,
    clear_layout: wgpu::BindGroupLayout,
    clear_pipelines: HashMap<(bool, bool, bool), Arc<wgpu::RenderPipeline>>,
    /// EFB copies by physical destination address.
    efb_copies: HashMap<u32, CopyTex>,
    copy_gen: u64,
}

impl GxRenderer {
    pub fn new(window: Arc<winit::window::Window>) -> anyhow::Result<Self> {
        // Graphics API from the settings (D3D12 / Vulkan / Metal / GL, or the
        // platform's best when "auto").
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: crate::settings::backends(),
            ..Default::default()
        });
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| anyhow::anyhow!("no GPU adapter"))?;
        let info = adapter.get_info();
        log::info!("[gx] GPU: {} ({:?})", info.name, info.backend);
        // 2x/8x MSAA need adapter-specific format features; 4x always works.
        let format_features =
            adapter.features() & wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("gx"),
                required_features: format_features,
                required_limits: wgpu::Limits {
                    max_sampled_textures_per_shader_stage: 16,
                    max_samplers_per_shader_stage: 16,
                    ..wgpu::Limits::default()
                },
            },
            None,
        ))?;
        let size = window.inner_size();
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| anyhow::anyhow!("surface unsupported"))?;
        // GX colours are plain 8-bit values with no gamma curve: an sRGB target
        // would re-encode them on write and lift every dark tone (a grey haze).
        let caps = surface.get_capabilities(&adapter);
        if let Some(f) = caps.formats.iter().find(|f| !f.is_srgb()) {
            config.format = *f;
        }
        log::info!("[gx] surface format {:?} (offered {:?})", config.format, caps.formats);
        config.present_mode = wgpu::PresentMode::AutoVsync;
        // COPY_SRC lets debug screenshots read the presented image back.
        config.usage |= wgpu::TextureUsages::COPY_SRC;
        surface.configure(&device, &config);
        let msaa = Self::pick_msaa(&adapter, config.format, crate::settings::get().msaa);

        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tev uniforms"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let mut entries = Vec::new();
        for i in 0..8 {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: i,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
        }
        for i in 0..8 {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 8 + i,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            });
        }
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tev textures"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tev"),
            bind_group_layouts: &[&uniform_layout, &texture_layout],
            push_constant_ranges: &[],
        });
        let efb_scale = Self::efb_scale(&config);
        let (efb, efb_msaa, depth) = Self::make_targets(&device, &config, efb_scale, msaa);
        let (blit_layout, blit_pipeline) = Self::make_blit(&device, config.format);
        let blit_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let blank = Arc::new(Self::upload(&device, &queue, 1, 1, &[255, 255, 255, 255]));
        let (copy_layout, copy_pipeline) = Self::make_copy(&device);
        let clear_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("efb clear"),
            entries: &[uniform_entry(0, wgpu::ShaderStages::VERTEX_FRAGMENT)],
        });
        Ok(Self {
            copy_layout,
            copy_pipeline,
            clear_layout,
            clear_pipelines: HashMap::new(),
            efb_copies: HashMap::new(),
            copy_gen: 0,
            surface,
            device,
            queue,
            config,
            depth,
            efb,
            efb_scale,
            msaa,
            efb_msaa,
            blit_layout,
            blit_pipeline,
            blit_sampler,
            uniform_layout,
            texture_layout,
            pipeline_layout,
            pipelines: HashMap::new(),
            textures: HashMap::new(),
            samplers: HashMap::new(),
            blank,
            texture_groups: HashMap::new(),
        })
    }

    /// EFB resolution multiplier: the 480-line GameCube frame is rendered at the
    /// chosen resolution's height (360p .. 4K), or the window's if larger.
    fn efb_scale(config: &wgpu::SurfaceConfiguration) -> f32 {
        let wanted = crate::settings::get().height.max(config.height);
        (wanted as f32 / 480.0).clamp(0.75, 5.0)
    }

    /// Where the game image goes in the window: centred at 4:3 (or 16:9 with the
    /// widescreen patch), black bars elsewhere. (x, y, w, h) in pixels.
    fn output_rect(&self) -> [f32; 4] {
        let (ww, wh) = (self.config.width as f32, self.config.height as f32);
        let aspect = if crate::settings::widescreen() { 16.0 / 9.0 } else { 4.0 / 3.0 };
        let (w, h) = if ww / wh > aspect { (wh * aspect, wh) } else { (ww, ww / aspect) };
        [((ww - w) / 2.0).floor(), ((wh - h) / 2.0).floor(), w.round(), h.round()]
    }

    /// The highest MSAA sample count <= `wanted` that both the colour and depth
    /// formats support on this GPU.
    fn pick_msaa(adapter: &wgpu::Adapter, format: wgpu::TextureFormat, wanted: u32) -> u32 {
        let ok = |n: u32| {
            [format, wgpu::TextureFormat::Depth32Float].iter().all(|f| {
                adapter.get_texture_format_features(*f).flags.sample_count_supported(n)
            })
        };
        let n = [8, 4, 2, 1].into_iter().find(|&n| n <= wanted.max(1) && ok(n)).unwrap_or(1);
        if n != wanted.max(1) {
            log::warn!("[gx] MSAA {wanted}x not supported here; using {n}x");
        }
        log::info!("[gx] MSAA {n}x");
        n
    }

    /// The EFB colour target (sampled by the blit), the multisampled colour
    /// target it is resolved from (MSAA only), and the depth buffer.
    fn make_targets(
        device: &wgpu::Device,
        config: &wgpu::SurfaceConfiguration,
        scale: f32,
        msaa: u32,
    ) -> (wgpu::TextureView, Option<wgpu::TextureView>, wgpu::TextureView) {
        let size = wgpu::Extent3d {
            width: (EFB_W as f32 * scale).round() as u32,
            height: (EFB_H as f32 * scale).round() as u32,
            depth_or_array_layers: 1,
        };
        let make = |label, format, usage, samples| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: samples,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                })
                .create_view(&Default::default())
        };
        let color = make(
            "efb",
            config.format,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            1,
        );
        let color_msaa = (msaa > 1).then(|| {
            make("efb msaa", config.format, wgpu::TextureUsages::RENDER_ATTACHMENT, msaa)
        });
        let depth = make(
            "efb depth",
            wgpu::TextureFormat::Depth32Float,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
            msaa,
        );
        (color, color_msaa, depth)
    }

    fn make_blit(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> (wgpu::BindGroupLayout, wgpu::RenderPipeline) {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit"),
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
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blit"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blit"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: "vs",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: "fs",
                targets: &[Some(format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
        });
        (layout, pipeline)
    }

    /// Pipeline that writes an EFB rectangle into an RGBA8 copy texture.
    fn make_copy(device: &wgpu::Device) -> (wgpu::BindGroupLayout, wgpu::RenderPipeline) {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("efb copy"),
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
                uniform_entry(2, wgpu::ShaderStages::VERTEX_FRAGMENT),
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("efb copy"),
            source: wgpu::ShaderSource::Wgsl(COPY_WGSL.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("efb copy"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("efb copy"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: "vs",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: "fs",
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
        });
        (layout, pipeline)
    }

    /// Clear pipeline for one combination of colour / alpha / depth update.
    fn clear_pipeline(&mut self, color: bool, alpha: bool, z: bool) -> Arc<wgpu::RenderPipeline> {
        if let Some(p) = self.clear_pipelines.get(&(color, alpha, z)) {
            return p.clone();
        }
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("efb clear"),
            source: wgpu::ShaderSource::Wgsl(CLEAR_WGSL.into()),
        });
        let layout = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("efb clear"),
            bind_group_layouts: &[&self.clear_layout],
            push_constant_ranges: &[],
        });
        let mut mask = wgpu::ColorWrites::empty();
        if color {
            mask |= wgpu::ColorWrites::COLOR;
        }
        if alpha {
            mask |= wgpu::ColorWrites::ALPHA;
        }
        let p = Arc::new(self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("efb clear"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: "vs",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: "fs",
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.config.format,
                    blend: None,
                    write_mask: mask,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: z,
                depth_compare: wgpu::CompareFunction::Always,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: self.msaa,
                ..Default::default()
            },
            multiview: None,
        }));
        self.clear_pipelines.insert((color, alpha, z), p.clone());
        p
    }

    /// Run an EFB copy to texture: render the source rectangle (at the EFB's
    /// upscaled resolution) into the copy's GPU texture, then do the copy's
    /// EFB clear. The EFB passes before it have ended, so `efb` is resolved.
    fn copy_efb(&mut self, enc: &mut wgpu::CommandEncoder, c: &crate::gx_host::EfbCopy) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        if c.depth {
            // ponytail: depth copies sample colour; the EFB depth isn't sampleable here.
            WARNED.call_once(|| log::warn!("[gx] EFB depth copy approximated with colour"));
        }
        let [x, y, w, h] = c.rect;
        let div = if c.half { 2.0 } else { 1.0 };
        let size = (
            ((w as f32 * self.efb_scale / div).round() as u32).max(1),
            ((h as f32 * self.efb_scale / div).round() as u32).max(1),
        );
        if self.efb_copies.get(&c.dest).map(|t| t.size) != Some(size) {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("efb copy"),
                size: wgpu::Extent3d {
                    width: size.0,
                    height: size.1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            self.copy_gen += 1;
            log::info!(
                "[gx] EFB copy target {:#010x}: {w}x{h}{} format {}{}",
                c.dest,
                if c.half { " (half)" } else { "" },
                c.format,
                if c.intensity { " intensity" } else { "" }
            );
            let view = Arc::new(tex.create_view(&Default::default()));
            self.efb_copies.insert(c.dest, CopyTex { tex, view, size, gen: self.copy_gen });
            if self.efb_copies.len() > 256 {
                // Games allocate copy buffers from a few fixed places; a flood
                // of addresses means stale ones are piling up.
                let keep = c.dest;
                self.efb_copies.retain(|&k, _| k == keep);
            }
        }
        // Debug: GCRECOMP_DUMP_COPIES=<dir> saves each copy texture now and then
        // (the previous frame's contents: this frame's pass isn't submitted yet).
        if let Ok(dir) = std::env::var("GCRECOMP_DUMP_COPIES") {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 400 == 200 {
                let t = &self.efb_copies[&c.dest];
                let path = format!("{dir}/copy_{:08x}_f{}{}.png", c.dest, c.format, if c.intensity { "i" } else { "" });
                self.save_texture(&t.tex, t.size, false, &path);
                log::info!("[gx] copy {:?} clear {:?}", c.rect, c.clear);
            }
        }
        let dest = self.efb_copies[&c.dest].view.clone();
        let mut u = Vec::with_capacity(32);
        for f in [
            x as f32 / EFB_W as f32,
            y as f32 / EFB_H as f32,
            w as f32 / EFB_W as f32,
            h as f32 / EFB_H as f32,
        ] {
            u.extend_from_slice(&f.to_ne_bytes());
        }
        for m in [c.format, c.intensity as u32, c.efb_alpha as u32, 0] {
            u.extend_from_slice(&m.to_ne_bytes());
        }
        let ubuf = self.create_buffer(&u, wgpu::BufferUsages::UNIFORM);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("efb copy"),
            layout: &self.copy_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&self.efb),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.blit_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: ubuf.as_entire_binding(),
                },
            ],
        });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("efb copy"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &dest,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.copy_pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        let Some(cl) = c.clear else {
            return;
        };
        if !(cl.color_write || cl.alpha_write || cl.depth_write) {
            return;
        }
        let pipeline = self.clear_pipeline(cl.color_write, cl.alpha_write, cl.depth_write);
        let mut u = Vec::with_capacity(32);
        for f in cl.color.iter().chain(&[cl.depth, 0.0, 0.0, 0.0]) {
            u.extend_from_slice(&f.to_ne_bytes());
        }
        let ubuf = self.create_buffer(&u, wgpu::BufferUsages::UNIFORM);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("efb clear"),
            layout: &self.clear_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: ubuf.as_entire_binding(),
            }],
        });
        let (fw, fh) = self.efb_size();
        let s = self.efb_scale;
        let sx = ((x as f32 * s) as u32).min(fw - 1);
        let sy = ((y as f32 * s) as u32).min(fh - 1);
        let sw = ((w as f32 * s).ceil() as u32).clamp(1, fw - sx);
        let sh = ((h as f32 * s).ceil() as u32).clamp(1, fh - sy);
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("efb clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: self.efb_msaa.as_ref().unwrap_or(&self.efb),
                resolve_target: self.efb_msaa.as_ref().map(|_| &self.efb),
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.set_scissor_rect(sx, sy, sw, sh);
        pass.draw(0..3, 0..1);
    }

    /// EFB render-target size in host pixels.
    fn efb_size(&self) -> (u32, u32) {
        (
            (EFB_W as f32 * self.efb_scale).round() as u32,
            (EFB_H as f32 * self.efb_scale).round() as u32,
        )
    }

    fn upload(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        w: u32,
        h: u32,
        rgba: &[u8],
    ) -> wgpu::TextureView {
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            tex.as_image_copy(),
            rgba,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(4 * w),
                rows_per_image: Some(h),
            },
            size,
        );
        tex.create_view(&Default::default())
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.device, &self.config);
        self.efb_scale = Self::efb_scale(&self.config);
        (self.efb, self.efb_msaa, self.depth) =
            Self::make_targets(&self.device, &self.config, self.efb_scale, self.msaa);
    }

    fn texture_view(&mut self, t: &Texture) -> Arc<wgpu::TextureView> {
        if !self.textures.contains_key(&t.hash) {
            if self.textures.len() > 4096 {
                self.textures.clear();
                self.texture_groups.clear();
            }
            let view = Self::upload(&self.device, &self.queue, t.width, t.height, &t.rgba);
            self.textures.insert(t.hash, Arc::new(view));
        }
        self.textures[&t.hash].clone()
    }

    fn sampler(&mut self, t: Option<&Texture>) -> Arc<wgpu::Sampler> {
        let key = t.map_or((0, 0, true, true), |t| {
            (t.desc.wrap_s, t.desc.wrap_t, t.desc.mag_linear, t.desc.min_linear)
        });
        let device = &self.device;
        self.samplers
            .entry(key)
            .or_insert_with(|| {
                let wrap = |w: u32| match w {
                    0 => wgpu::AddressMode::ClampToEdge,
                    2 => wgpu::AddressMode::MirrorRepeat,
                    _ => wgpu::AddressMode::Repeat,
                };
                let filt = |l: bool| {
                    if l {
                        wgpu::FilterMode::Linear
                    } else {
                        wgpu::FilterMode::Nearest
                    }
                };
                Arc::new(device.create_sampler(&wgpu::SamplerDescriptor {
                    address_mode_u: wrap(key.0),
                    address_mode_v: wrap(key.1),
                    mag_filter: filt(key.2),
                    min_filter: filt(key.3),
                    ..Default::default()
                }))
            })
            .clone()
    }

    fn pipeline(&mut self, d: &DrawCmd) -> Arc<wgpu::RenderPipeline> {
        let ops = tev::pixel_ops(&d.state);
        let ops_key = pixel_ops_key(&ops);
        let key = (d.shader_key, ops_key);
        if let Some(p) = self.pipelines.get(&key) {
            return p.clone();
        }
        let source = tev::generate_wgsl(&d.state);
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tev"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let mut attrs = vec![
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 32,
                shader_location: 2,
            },
        ];
        for i in 0..8u32 {
            attrs.push(wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 48 + 12 * i as u64,
                shader_location: 3 + i,
            });
        }
        let (blend, write_mask) = map_blend(&ops);
        let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tev"),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: "vs_main",
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: (VERTEX_FLOATS * 4) as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &attrs,
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: "fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.config.format,
                    blend,
                    write_mask,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                front_face: wgpu::FrontFace::Cw,
                cull_mode: map_cull(&ops),
                ..Default::default()
            },
            depth_stencil: Some(map_depth(&ops)),
            multisample: wgpu::MultisampleState {
                count: self.msaa,
                ..Default::default()
            },
            multiview: None,
        });
        let p = Arc::new(pipeline);
        self.pipelines.insert(key, p.clone());
        p
    }

    pub fn draw(&mut self, frame: &Frame) -> anyhow::Result<()> {
        let start = std::time::Instant::now();
        let r = self.draw_inner(frame);
        static TOTAL: std::sync::Mutex<(std::time::Duration, u32)> =
            std::sync::Mutex::new((std::time::Duration::ZERO, 0));
        let mut t = TOTAL.lock().unwrap();
        t.0 += start.elapsed();
        t.1 += 1;
        if t.1 == 120 {
            log::info!("[gx] render: {:?} per presented frame", t.0 / 120);
            *t = Default::default();
        }
        r
    }

    fn draw_inner(&mut self, frame: &Frame) -> anyhow::Result<()> {
        let output = match self.surface.get_current_texture() {
            Ok(o) => o,
            Err(_) => {
                self.surface.configure(&self.device, &self.config);
                self.surface.get_current_texture()?
            }
        };
        // Debug screenshots render into an offscreen texture: a minimized or
        // covered window's swapchain image can't be read back reliably.
        static DRAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = DRAWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let shot_path = SHOT_REQUEST
            .lock()
            .ok()
            .and_then(|mut r| r.take())
            .or_else(|| {
                let dir = std::env::var("GCRECOMP_SHOT").ok().filter(|_| n % 300 == 150)?;
                Some(format!("{dir}/shot_{n:05}.png"))
            });
        let shot_dir = shot_path;
        let offscreen = shot_dir.as_ref().map(|_| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("shot target"),
                size: wgpu::Extent3d {
                    width: self.config.width,
                    height: self.config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let view = match &offscreen {
            Some(t) => t.create_view(&Default::default()),
            None => output.texture.create_view(&Default::default()),
        };
        let (sx, sy) = (self.efb_scale, self.efb_scale);

        // Build all GPU resources first; the render pass borrows them. Vertices and
        // uniforms for the whole frame go into one buffer each (uniforms addressed
        // by dynamic offset): thousands of tiny buffers per frame are too slow.
        let align = self.device.limits().min_uniform_buffer_offset_alignment as usize;
        let ubo_size = frame
            .draws
            .iter()
            .map(|d| d.uniforms.len())
            .max()
            .unwrap_or(0)
            .max(16)
            .next_multiple_of(16);
        let stride = ubo_size.next_multiple_of(align);
        // A frame built from bad FIFO data can hold millions of draws or
        // vertices: more than one GPU buffer can hold (wgpu panics). Keep what
        // fits and drop the rest of the frame.
        let max_buf = self.device.limits().max_buffer_size.min(usize::MAX as u64) as usize;
        let n_draws = frame.draws.len().min((max_buf / stride).max(1));
        let max_floats = max_buf / 4;
        let mut dropped_verts = 0usize;
        let mut ubo = vec![0u8; stride * n_draws.max(1)];
        let mut floats: Vec<f32> = Vec::new();
        let mut prepared = Vec::with_capacity(n_draws);
        for (i, d) in frame.draws.iter().take(n_draws).enumerate() {
            let pipeline = self.pipeline(d);
            ubo[i * stride..i * stride + d.uniforms.len()].copy_from_slice(&d.uniforms);
            let textures = self.texture_group(d);
            let first = (floats.len() / VERTEX_FLOATS) as u32;
            let fits = floats.len() + d.vertices.len() * VERTEX_FLOATS <= max_floats;
            if !fits {
                dropped_verts += d.vertices.len();
            }
            let verts: &[_] = if fits { &d.vertices } else { &[] };
            floats.reserve(verts.len() * VERTEX_FLOATS);
            for v in verts {
                floats.extend_from_slice(&v.clip);
                floats.extend_from_slice(&v.color[0]);
                floats.extend_from_slice(&v.color[1]);
                for t in &v.tex {
                    floats.extend_from_slice(t);
                }
            }
            prepared.push(Prepared {
                pipeline,
                uniform_offset: (i * stride) as u32,
                textures,
                first,
                count: verts.len() as u32,
                viewport: d.viewport,
                scissor: d.scissor,
            });
        }
        if n_draws < frame.draws.len() || dropped_verts > 0 {
            log::warn!(
                "[gx] frame too big for the GPU ({} draws, {} vertices dropped): bad FIFO data?",
                frame.draws.len() - n_draws,
                dropped_verts
            );
        }
        let ubuf = self.create_buffer(&ubo, wgpu::BufferUsages::UNIFORM);
        let uniforms = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &ubuf,
                    offset: 0,
                    size: std::num::NonZeroU64::new(ubo_size as u64),
                }),
            }],
        });
        if floats.is_empty() {
            floats.resize(VERTEX_FLOATS, 0.0);
        }
        let vbuf = self.create_buffer(bytemuck_f32(&floats), wgpu::BufferUsages::VERTEX);

        let mut enc = self.device.create_command_encoder(&Default::default());
        // The EFB is drawn in passes split at each copy to texture: the copy
        // reads what was drawn up to that point and may clear it afterwards.
        let c = frame.clear_color;
        let mut clear = Some((
            wgpu::Color {
                r: c[0] as f64,
                g: c[1] as f64,
                b: c[2] as f64,
                a: 1.0,
            },
            frame.clear_depth,
        ));
        let mut start = 0;
        let mut copies = frame.copies.iter().peekable();
        loop {
            let end = copies.peek().map_or(prepared.len(), |c| c.at.clamp(start, prepared.len()));
            if end > start || clear.is_some() {
                self.efb_pass(&mut enc, &prepared[start..end], clear.take(), &uniforms, &vbuf, (sx, sy));
            }
            start = end;
            match copies.next() {
                Some(copy) => self.copy_efb(&mut enc, copy),
                None => break,
            }
        }
        self.blit(&mut enc, &view, frame.xfb_rect);
        self.queue.submit([enc.finish()]);
        if let (Some(dir), Some(t)) = (shot_dir, offscreen.as_ref()) {
            self.capture(t, &dir, n);
        }
        output.present();
        Ok(())
    }

    /// Draw `draws` into the EFB; the first pass of a frame clears it.
    fn efb_pass(
        &self,
        enc: &mut wgpu::CommandEncoder,
        draws: &[Prepared],
        clear: Option<(wgpu::Color, f32)>,
        uniforms: &wgpu::BindGroup,
        vbuf: &wgpu::Buffer,
        (sx, sy): (f32, f32),
    ) {
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("efb"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: self.efb_msaa.as_ref().unwrap_or(&self.efb),
                resolve_target: self.efb_msaa.as_ref().map(|_| &self.efb),
                ops: wgpu::Operations {
                    load: clear.map_or(wgpu::LoadOp::Load, |c| wgpu::LoadOp::Clear(c.0)),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.depth,
                depth_ops: Some(wgpu::Operations {
                    load: clear.map_or(wgpu::LoadOp::Load, |c| wgpu::LoadOp::Clear(c.1)),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        let (tw, th) = self.efb_size();
        let (fw, fh) = (tw as f32, th as f32);
        pass.set_vertex_buffer(0, vbuf.slice(..));
        let mut last_scissor = None;
        let markers = crate::dbgtools::gx_markers();
        for (draw_no, p) in draws.iter().enumerate() {
            if markers {
                // Shows up per draw in RenderDoc / PIX captures.
                pass.insert_debug_marker(&format!("GX draw {draw_no}: {} vertices", p.count));
            }
            if last_scissor != Some(p.scissor) {
                last_scissor = Some(p.scissor);
                let [x, y, w, h] = p.scissor;
                let x0 = ((x as f32 * sx).round() as u32).min(tw);
                let y0 = ((y as f32 * sy).round() as u32).min(th);
                let x1 = (((x + w) as f32 * sx).round() as u32).clamp(x0, tw);
                let y1 = (((y + h) as f32 * sy).round() as u32).clamp(y0, th);
                if x1 == x0 || y1 == y0 {
                    last_scissor = None;
                    continue; // empty scissor: nothing can be drawn
                }
                pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
            }
            let [x, y, w, h, zmin, zmax] = p.viewport;
            // Clamp to the target: wgpu rejects viewports outside it.
            let (vx, vy) = ((x * sx).clamp(0.0, fw - 1.0), (y * sy).clamp(0.0, fh - 1.0));
            let vw = (w * sx).min(fw - vx).max(1.0);
            let vh = (h * sy).min(fh - vy).max(1.0);
            pass.set_viewport(
                vx,
                vy,
                vw,
                vh,
                zmin.clamp(0.0, 1.0),
                zmax.clamp(zmin.clamp(0.0, 1.0), 1.0),
            );
            pass.set_pipeline(&p.pipeline);
            pass.set_bind_group(0, uniforms, &[p.uniform_offset]);
            pass.set_bind_group(1, &p.textures, &[]);
            pass.draw(p.first..p.first + p.count, 0..1);
        }
    }

    /// Scale the XFB copy region of the EFB to fill `target`.
    fn blit(&self, enc: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, rect: [u32; 4]) {
        let [x, y, w, h] = rect;
        let (w, h) = if w == 0 || h == 0 { (EFB_W, 480) } else { (w, h) };
        let norm = [
            x as f32 / EFB_W as f32,
            y as f32 / EFB_H as f32,
            w as f32 / EFB_W as f32,
            h as f32 / EFB_H as f32,
        ];
        let bytes: Vec<u8> = norm.iter().flat_map(|f| f.to_ne_bytes()).collect();
        let ubuf = self.create_buffer(&bytes, wgpu::BufferUsages::UNIFORM);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blit"),
            layout: &self.blit_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&self.efb),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.blit_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: ubuf.as_entire_binding(),
                },
            ],
        });
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("xfb"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&self.blit_pipeline);
        pass.set_bind_group(0, &group, &[]);
        let [x, y, w, h] = self.output_rect();
        pass.set_viewport(x, y, w, h, 0.0, 1.0);
        pass.draw(0..3, 0..1);
    }

    fn texture_group(&mut self, d: &DrawCmd) -> Arc<wgpu::BindGroup> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for t in &d.textures {
            match t {
                Some(t) => {
                    t.hash.hash(&mut h);
                    if let Some(dest) = t.efb {
                        self.efb_copies.get(&dest).map_or(0, |c| c.gen).hash(&mut h);
                    }
                    (t.desc.wrap_s, t.desc.wrap_t, t.desc.mag_linear, t.desc.min_linear).hash(&mut h);
                }
                None => 0u64.hash(&mut h),
            }
        }
        let key = h.finish();
        if let Some(g) = self.texture_groups.get(&key) {
            return g.clone();
        }
        let mut views = Vec::with_capacity(8);
        let mut samplers = Vec::with_capacity(8);
        for t in &d.textures {
            views.push(match t {
                Some(t) if t.efb.is_some() => t
                    .efb
                    .and_then(|dest| self.efb_copies.get(&dest))
                    .map_or_else(|| self.blank.clone(), |c| c.view.clone()),
                Some(t) => self.texture_view(t),
                None => self.blank.clone(),
            });
            samplers.push(self.sampler(t.as_deref()));
        }
        let mut entries = Vec::with_capacity(16);
        for (i, v) in views.iter().enumerate() {
            entries.push(wgpu::BindGroupEntry {
                binding: i as u32,
                resource: wgpu::BindingResource::TextureView(v),
            });
        }
        for (i, s) in samplers.iter().enumerate() {
            entries.push(wgpu::BindGroupEntry {
                binding: 8 + i as u32,
                resource: wgpu::BindingResource::Sampler(s),
            });
        }
        let group = Arc::new(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.texture_layout,
            entries: &entries,
        }));
        if self.texture_groups.len() > 8192 {
            self.texture_groups.clear();
        }
        self.texture_groups.insert(key, group.clone());
        group
    }

    /// Debug aid: read the presented image back and save it as a PNG.
    fn capture(&self, tex: &wgpu::Texture, path: &str, _n: u64) {
        let bgra = matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        self.save_texture(tex, (self.config.width, self.config.height), bgra, path);
    }

    /// Read a 4-byte-per-pixel texture back and save it as an opaque PNG.
    fn save_texture(&self, tex: &wgpu::Texture, (w, h): (u32, u32), bgra: bool, path: &str) {
        let row = (w * 4 + 255) / 256 * 256;
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shot"),
            size: (row * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::ImageCopyBuffer {
                buffer: &buf,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([enc.finish()]);
        let slice = buf.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        self.device.poll(wgpu::Maintain::Wait);
        let data = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let line = &data[(y * row) as usize..(y * row + w * 4) as usize];
            for px in line.chunks_exact(4) {
                if bgra {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                } else {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
        }
        drop(data);
        buf.unmap();
        if let Some(dir) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(f) = std::fs::File::create(&path) {
            let mut e = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            if let Ok(mut wr) = e.write_header() {
                let _ = wr.write_image_data(&rgba);
            }
        }
        log::info!("[shot] {path}");
    }

    fn create_buffer(&self, data: &[u8], usage: wgpu::BufferUsages) -> wgpu::Buffer {
        use wgpu::util::DeviceExt;
        // Uniform buffers need a 16-byte-multiple size.
        let mut padded;
        let contents = if data.len() % 16 != 0 || data.is_empty() {
            padded = data.to_vec();
            padded.resize((data.len() + 15) / 16 * 16 + if data.is_empty() { 16 } else { 0 }, 0);
            &padded[..]
        } else {
            data
        };
        self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents,
            usage,
        })
    }
}

fn uniform_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn pixel_ops_key(ops: &tev::PixelOps) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ops.hash(&mut h);
    h.finish()
}

fn map_factor(f: tev::BlendFactor) -> wgpu::BlendFactor {
    use tev::BlendFactor as G;
    use wgpu::BlendFactor as W;
    match f {
        G::Zero => W::Zero,
        G::One => W::One,
        G::SrcColor => W::Src,
        G::InvSrcColor => W::OneMinusSrc,
        G::DstColor => W::Dst,
        G::InvDstColor => W::OneMinusDst,
        G::SrcAlpha => W::SrcAlpha,
        G::InvSrcAlpha => W::OneMinusSrcAlpha,
        G::DstAlpha => W::DstAlpha,
        G::InvDstAlpha => W::OneMinusDstAlpha,
    }
}

fn map_blend(ops: &tev::PixelOps) -> (Option<wgpu::BlendState>, wgpu::ColorWrites) {
    let mut mask = wgpu::ColorWrites::empty();
    if ops.color_write {
        mask |= wgpu::ColorWrites::COLOR;
    }
    if ops.alpha_write {
        mask |= wgpu::ColorWrites::ALPHA;
    }
    let b = ops.blend;
    // ponytail: logic ops aren't expressible in wgpu; they draw unblended.
    let blend = if b.enabled && ops.logic_op.is_none() {
        let comp = if b.subtract {
            // GX subtract ignores the factors: dst - src.
            wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::ReverseSubtract,
            }
        } else {
            wgpu::BlendComponent {
                src_factor: map_factor(b.src),
                dst_factor: map_factor(b.dst),
                operation: wgpu::BlendOperation::Add,
            }
        };
        Some(wgpu::BlendState {
            color: comp,
            alpha: comp,
        })
    } else {
        None
    };
    (blend, mask)
}

fn map_cull(ops: &tev::PixelOps) -> Option<wgpu::Face> {
    // GX "cull all" still rasterises nothing but the pipeline can't express that;
    // treat it as no culling (such draws are rare and usually depth-only).
    match ops.cull {
        tev::Cull::None | tev::Cull::All => None,
        tev::Cull::Back => Some(wgpu::Face::Back),
        tev::Cull::Front => Some(wgpu::Face::Front),
    }
}

fn map_depth(ops: &tev::PixelOps) -> wgpu::DepthStencilState {
    use tev::Compare as G;
    use wgpu::CompareFunction as W;
    let compare = match ops.depth_test {
        None => W::Always,
        Some(G::Never) => W::Never,
        Some(G::Less) => W::Less,
        Some(G::Equal) => W::Equal,
        Some(G::LessEqual) => W::LessEqual,
        Some(G::Greater) => W::Greater,
        Some(G::NotEqual) => W::NotEqual,
        Some(G::GreaterEqual) => W::GreaterEqual,
        Some(G::Always) => W::Always,
    };
    // Debug switch: GCRECOMP_NODEPTH disables depth testing to isolate depth bugs.
    let (compare, write) = if std::env::var("GCRECOMP_NODEPTH").is_ok() {
        (W::Always, false)
    } else {
        (compare, ops.depth_write && ops.depth_test.is_some())
    };
    wgpu::DepthStencilState {
        format: wgpu::TextureFormat::Depth32Float,
        depth_write_enabled: write,
        depth_compare: compare,
        stencil: Default::default(),
        bias: Default::default(),
    }
}

/// View an f32 slice as bytes (native endian) for buffer upload.
fn bytemuck_f32(f: &[f32]) -> &[u8] {
    // SAFETY: f32 has no padding or invalid bit patterns, and u8 has alignment 1.
    unsafe { std::slice::from_raw_parts(f.as_ptr().cast(), std::mem::size_of_val(f)) }
}
