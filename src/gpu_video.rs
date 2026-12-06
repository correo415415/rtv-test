//! gpu_video.rs — GUI: YUV → RGB on the GPU (wgpu).
//!
//! With `decoder::YUV_OUT` the decoder leaves SDR frames as planar YUV
//! 4:2:0 at their NATIVE size (sws only for format changes or a >2×
//! downscale, see `decoder::yuv_out_dims`): no scaling and no per-pixel
//! color math on the CPU, half the bytes of RGB24 and no RGB → RGBA
//! expansion when uploading. The linear sampler scales to the window. Here the three planes go to R8 textures
//! and a fragment shader applies the frame's matrix and range
//! (`color::yuv_to_rgb`, the same coefficients sws uses). The picture
//! is drawn through an egui paint callback, so the OSD still paints on
//! top. Frames that arrive as RGB24 (HDR tone-mapped, rotated, RGB
//! sources, bitmap subtitles burned in) keep using the egui texture.

use crate::decoder::RgbFrame;
use eframe::egui_wgpu::{self, wgpu};
use std::sync::Arc;

const SHADER: &str = r#"
struct Params {
    r: vec4<f32>,
    g: vec4<f32>,
    b: vec4<f32>,
    // x = 1: the target is an sRGB format (it re-encodes on write,
    // so hand it linear values).
    flags: vec4<f32>,
};
@group(0) @binding(0) var ty: texture_2d<f32>;
@group(0) @binding(1) var tu: texture_2d<f32>;
@group(0) @binding(2) var tv: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> p: Params;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    // Two triangles covering the viewport (= the callback rect).
    var xy = array<vec2<f32>, 6>(
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0));
    let v = xy[i];
    var o: VOut;
    o.pos = vec4(v, 0.0, 1.0);
    o.uv = vec2((v.x + 1.0) * 0.5, (1.0 - v.y) * 0.5);
    return o;
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3(2.4));
    return select(hi, lo, c <= vec3(0.04045));
}

@fragment
fn fs(i: VOut) -> @location(0) vec4<f32> {
    let yuv = vec4(textureSample(ty, samp, i.uv).r, textureSample(tu, samp, i.uv).r,
                   textureSample(tv, samp, i.uv).r, 1.0);
    var rgb = clamp(vec3(dot(p.r, yuv), dot(p.g, yuv), dot(p.b, yuv)), vec3(0.0), vec3(1.0));
    if (p.flags.x > 0.5) {
        rgb = to_linear(rgb);
    }
    return vec4(rgb, 1.0);
}
"#;

struct Planes {
    w: u32,
    h: u32,
    tex: [wgpu::Texture; 3],
    bind: wgpu::BindGroup,
}

struct Resources {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    srgb: bool,
    planes: Option<Planes>,
    uploaded: u64,
}

/// Sets the pipeline up once (eframe creation context). Returns false
/// when there's no wgpu renderer (then the CPU path is used).
pub fn install(rs: Option<&egui_wgpu::RenderState>) -> bool {
    let Some(rs) = rs else { return false };
    let device = &rs.device;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("rtv-yuv"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("rtv-yuv"),
        entries: &[
            tex_entry(0),
            tex_entry(1),
            tex_entry(2),
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 4,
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
    let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("rtv-yuv"),
        bind_group_layouts: &[Some(&layout)],
        ..Default::default()
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rtv-yuv"),
        layout: Some(&pl),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: rs.target_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("rtv-yuv"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let params = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rtv-yuv"),
        size: 64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    rs.renderer.write().callback_resources.insert(Resources {
        pipeline,
        layout,
        sampler,
        params,
        srgb: rs.target_format.is_srgb(),
        planes: None,
        uploaded: 0,
    });
    true
}

/// Paint callback for one YUV frame (`id` changes with every new
/// frame; the upload happens once per id).
pub struct VideoCallback {
    pub frame: Arc<RgbFrame>,
    pub id: u64,
}

impl egui_wgpu::CallbackTrait for VideoCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        res: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(r) = res.get_mut::<Resources>() else { return Vec::new() };
        let (Some(meta), f) = (self.frame.yuv, &self.frame) else { return Vec::new() };
        if r.uploaded == self.id {
            return Vec::new();
        }
        let (w, h) = (f.width, f.height);
        let (cw, ch) = (w / 2, h / 2);
        if f.data.len() < (w * h + 2 * cw * ch) as usize || cw == 0 || ch == 0 {
            return Vec::new();
        }
        if r.planes.as_ref().is_none_or(|p| p.w != w || p.h != h) {
            let mk = |pw, ph| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("rtv-yuv-plane"),
                    size: wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let tex = [mk(w, h), mk(cw, ch), mk(cw, ch)];
            let views: Vec<_> = tex.iter().map(|t| t.create_view(&Default::default())).collect();
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rtv-yuv"),
                layout: &r.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&views[0]) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&views[1]) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&views[2]) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&r.sampler) },
                    wgpu::BindGroupEntry { binding: 4, resource: r.params.as_entire_binding() },
                ],
            });
            r.planes = Some(Planes { w, h, tex, bind });
        }
        let Some(p) = r.planes.as_ref() else { return Vec::new() };
        let ysz = (w * h) as usize;
        let csz = (cw * ch) as usize;
        let planes = [(&f.data[..ysz], w, h), (&f.data[ysz..ysz + csz], cw, ch), (&f.data[ysz + csz..ysz + 2 * csz], cw, ch)];
        for (t, (bytes, pw, ph)) in p.tex.iter().zip(planes) {
            queue.write_texture(
                t.as_image_copy(),
                bytes,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pw), rows_per_image: Some(ph) },
                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
            );
        }
        let m = crate::color::yuv_to_rgb(&meta);
        let mut u = [0f32; 16];
        for (row, dst) in m.iter().zip(u.chunks_mut(4)) {
            dst.copy_from_slice(row);
        }
        u[12] = if r.srgb { 1.0 } else { 0.0 };
        let bytes: Vec<u8> = u.iter().flat_map(|v| v.to_ne_bytes()).collect();
        queue.write_buffer(&r.params, 0, &bytes);
        r.uploaded = self.id;
        Vec::new()
    }

    fn paint(
        &self,
        _info: eframe::egui::PaintCallbackInfo,
        rp: &mut wgpu::RenderPass<'static>,
        res: &egui_wgpu::CallbackResources,
    ) {
        let Some(r) = res.get::<Resources>() else { return };
        let Some(p) = r.planes.as_ref() else { return };
        rp.set_pipeline(&r.pipeline);
        rp.set_bind_group(0, &p.bind, &[]);
        rp.draw(0..6, 0..1);
    }
}
