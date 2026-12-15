//! End-to-end: a hand-built GX command stream through fifo -> vertex -> xf -> tev.

use gcrecomp_gx::fifo::FifoProcessor;
use gcrecomp_gx::{tev, vertex, xf, GxEvent, Primitive};

fn cp(out: &mut Vec<u8>, reg: u8, v: u32) {
    out.push(0x08);
    out.push(reg);
    out.extend_from_slice(&v.to_be_bytes());
}

fn xf_load(out: &mut Vec<u8>, addr: u16, words: &[u32]) {
    out.push(0x10);
    out.extend_from_slice(&(((words.len() as u32 - 1) << 16) | addr as u32).to_be_bytes());
    for w in words {
        out.extend_from_slice(&w.to_be_bytes());
    }
}

fn bp(out: &mut Vec<u8>, reg: u8, v: u32) {
    out.push(0x61);
    out.extend_from_slice(&((reg as u32) << 24 | (v & 0xFF_FFFF)).to_be_bytes());
}

fn f(x: f32) -> u32 {
    x.to_bits()
}

#[test]
fn triangle_reaches_clip_space_and_shader_validates() {
    let mut s = Vec::new();
    // VCD: position direct, color0 direct. VAT0: pos xyz f32, clr0 rgba8888.
    cp(&mut s, 0x50, 1 << 9 | 1 << 13);
    cp(&mut s, 0x60, 0);
    cp(&mut s, 0x70, 1 | 4 << 1 | 1 << 13 | 5 << 14);
    // Position matrix 0 = identity, matrix index A = 0.
    cp(&mut s, 0x30, 0);
    xf_load(
        &mut s,
        0,
        &[f(1.0), 0, 0, 0, 0, f(1.0), 0, 0, 0, 0, f(1.0), 0],
    );
    // Orthographic projection mapping x,y in -1..1 straight through, z in -1..0.
    xf_load(
        &mut s,
        0x1020,
        &[f(1.0), 0, f(1.0), 0, f(1.0), f(0.0), 1],
    );
    // Viewport 640x480 (GXSetViewport packing, incl. the 342 offset).
    xf_load(
        &mut s,
        0x101A,
        &[
            f(320.0),
            f(-240.0),
            f(16_777_215.0),
            f(342.0 + 320.0),
            f(342.0 + 240.0),
            f(16_777_215.0),
        ],
    );
    // One color channel, lighting off, material from vertex.
    xf_load(&mut s, 0x1009, &[1]);
    xf_load(&mut s, 0x100E, &[1]);
    xf_load(&mut s, 0x1010, &[1]);
    // genmode: 1 color channel, 1 TEV stage; stage 0 outputs RASC/RASA.
    bp(&mut s, 0x00, 1 << 4);
    bp(&mut s, 0x28, 0 | 7 << 3 | 0 << 7); // no texture, color0a0
    bp(&mut s, 0xC0, 0xF << 12 | 0xF << 8 | 0xF << 4 | 0xA); // d = RASC
    bp(&mut s, 0xC1, 7 << 13 | 7 << 10 | 7 << 7 | 5 << 4); // d = RASA
    bp(&mut s, 0xF3, 7 << 16 | 7 << 19); // alpha test always
    // Draw one triangle.
    s.push(0x90);
    s.extend_from_slice(&3u16.to_be_bytes());
    for (x, y) in [(-1.0f32, -1.0f32), (1.0, -1.0), (0.0, 1.0)] {
        for c in [x, y, -0.5] {
            s.extend_from_slice(&c.to_be_bytes());
        }
        s.extend_from_slice(&[255, 0, 0, 255]);
    }
    // Display copy with clear.
    bp(&mut s, 0x52, 1 << 14 | 1 << 11);

    let ram = vec![0u8; 24 << 20];
    let mut fifo = FifoProcessor::new();
    let (mut draws, mut events) = (Vec::new(), Vec::new());
    fifo.feed(&s, &ram, &mut draws, &mut events);

    assert_eq!(draws.len(), 1);
    let d = &draws[0];
    assert_eq!(d.prim, Primitive::Triangles);
    assert_eq!(vertex::vertex_size(&d.state, 0), 16);
    assert!(matches!(events[0], GxEvent::EfbCopy { to_xfb: true, clear: true, .. }));

    let verts = vertex::decode(d, &ram);
    assert_eq!(verts.len(), 3);
    assert_eq!(verts[2].pos, [0.0, 1.0, -0.5]);
    assert_eq!(verts[0].clr[0], [1.0, 0.0, 0.0, 1.0]);

    let clip = xf::transform(&d.state, &verts);
    let ndc = |v: &gcrecomp_gx::ClipVertex| [v.clip[0] / v.clip[3], v.clip[1] / v.clip[3]];
    assert_eq!(ndc(&clip[0]), [-1.0, -1.0]);
    assert_eq!(ndc(&clip[2]), [0.0, 1.0]);
    let z = clip[0].clip[2] / clip[0].clip[3];
    assert!((0.0..=1.0).contains(&z), "depth {z} outside 0..1");
    assert_eq!(clip[0].color[0], [1.0, 0.0, 0.0, 1.0]);

    let [_, _, w, h, ..] = xf::viewport(&d.state);
    assert_eq!((w, h), (640.0, 480.0));

    let src = tev::generate_wgsl(&d.state);
    let module = naga::front::wgsl::parse_str(&src).expect("wgsl parses");
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .expect("wgsl validates");
}
