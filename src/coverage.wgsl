struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) run: vec4u,
}

@group(0) @binding(0) var<uniform> viewport: vec2f;
@group(0) @binding(1) var<storage, read> coverage: array<u32>;

@vertex
fn vertex(@builtin(vertex_index) i: u32, @location(0) run: vec4u) -> Vertex {
    let origin = vec2u(run.x & 65535u, run.x >> 16u);
    let corner = vec2u(i & 1u, i >> 1u);
    let pixel = vec2f(origin + corner * vec2u(run.y, 4u)) - vec2f(0.,128.);
    let ndc = pixel / viewport * vec2f(2., -2.) + vec2f(-1., 1.);
    return Vertex(vec4f(ndc, 0., 1.), run);
}

@fragment
fn fragment(input: Vertex) -> @location(0) vec4f {
    let run = input.run;
    var color = unpack4x8unorm(run.w);
    if run.z != 0xffffffffu {
        let column = u32(input.position.x) - (run.x & 65535u);
        let samples = coverage[run.z + column];
        color.a *= unpack4x8unorm(samples)[(u32(input.position.y) - (run.x >> 16u)) & 3u];
    }
    return color;
}
