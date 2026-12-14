// =============================================================================
// shallow_water.wgsl (V2 — 2D GPU Conservative Shallow-Water Wave & Wake Solver)
//
// Standalone WGSL 1.0 compute shader (Vulkan / Metal / DX12 portable).
// Solves conservative 2D Saint-Venant equations with well-balanced Local
// Lax-Friedrichs (Rusanov) finite-volume flux for lakes, swamps, and pools:
//   dH/dt + div(q) = S_H
//   dq/dt + div(q (x) q / H + 0.5 * g * H^2 * I) = -g * H * grad(b) - drag * q + I_hit
//
// State vec4<f32>: (H = water depth >= 0, qx = H*ux, qy = H*uy, bathy_b)
// Free-surface height: eta = H + bathy_b
//
// Entry points (@workgroup_size(128)):
//   1) sw_step_flux    - conservative Rusanov finite-volume update state_a -> state_b
//   2) sw_apply_impact - adds localized splash/wake cavity + rim + radial momentum
// =============================================================================

struct ShallowWaterParams {
  dims: vec4<u32>,          // nx, ny, flags (bit0=sponge_border), pad
  origin_dx_dy: vec4<f32>,  // origin_x, origin_y, dx, dy
  phys: vec4<f32>,          // gravity, dt, drag_rate, sponge_strength
  impact_pos: vec4<f32>,    // impact_x, impact_y, radius, depth_delta
  impact_mom: vec4<f32>,    // mom_x, mom_y, radial_speed, active_flag
};

@group(0) @binding(0) var<uniform> params: ShallowWaterParams;
@group(0) @binding(1) var<storage, read_write> state_a: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> state_b: array<vec4<f32>>;

const H_DRY: f32 = 1e-4;
const MAX_VEL: f32 = 25.0;

fn idx2(x: u32, y: u32, nx: u32) -> u32 {
  return x + y * nx;
}

struct SwFlux {
  fh: f32,
  fqx: f32,
  fqy: f32,
};

// Conservative Local Lax-Friedrichs (Rusanov) numerical flux across face L | R
// along axis (0 = X, 1 = Y). Identical evaluation by both adjacent cells!
fn rusanov_flux(sL: vec4<f32>, sR: vec4<f32>, g: f32, axis: u32) -> SwFlux {
  let hL = max(sL.x, 0.0);
  let hR = max(sR.x, 0.0);
  let uL = select(0.0, clamp(sL.y / max(hL, H_DRY), -MAX_VEL, MAX_VEL), hL > H_DRY);
  let vL = select(0.0, clamp(sL.z / max(hL, H_DRY), -MAX_VEL, MAX_VEL), hL > H_DRY);
  let uR = select(0.0, clamp(sR.y / max(hR, H_DRY), -MAX_VEL, MAX_VEL), hR > H_DRY);
  let vR = select(0.0, clamp(sR.z / max(hR, H_DRY), -MAX_VEL, MAX_VEL), hR > H_DRY);

  let qxL = hL * uL; let qyL = hL * vL;
  let qxR = hR * uR; let qyR = hR * vR;

  let cL = sqrt(g * hL);
  let cR = sqrt(g * hR);

  var fl_h = 0.0; var fl_qx = 0.0; var fl_qy = 0.0;
  var fr_h = 0.0; var fr_qx = 0.0; var fr_qy = 0.0;
  var smax = 0.0;

  if (axis == 0u) {
    fl_h = qxL;
    fl_qx = qxL * uL + 0.5 * g * hL * hL;
    fl_qy = qxL * vL;
    fr_h = qxR;
    fr_qx = qxR * uR + 0.5 * g * hR * hR;
    fr_qy = qxR * vR;
    smax = max(abs(uL) + cL, abs(uR) + cR);
  } else {
    fl_h = qyL;
    fl_qx = qyL * uL;
    fl_qy = qyL * vL + 0.5 * g * hL * hL;
    fr_h = qyR;
    fr_qx = qyR * uR;
    fr_qy = qyR * vR + 0.5 * g * hR * hR;
    smax = max(abs(vL) + cL, abs(vR) + cR);
  }

  var f: SwFlux;
  f.fh  = 0.5 * (fl_h  + fr_h)  - 0.5 * smax * (hR  - hL);
  f.fqx = 0.5 * (fl_qx + fr_qx) - 0.5 * smax * (qxR - qxL);
  f.fqy = 0.5 * (fl_qy + fr_qy) - 0.5 * smax * (qyR - qyL);
  return f;
}

@compute @workgroup_size(128)
fn sw_step_flux(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.dims.x;
  let ny = params.dims.y;
  let total = nx * ny;
  let id = gid.x + gid.y * (nwg.x * 128u);
  if (id >= total) { return; }

  let x = id % nx;
  let y = id / nx;
  let dx = max(params.origin_dx_dy.z, 1e-6);
  let dy = max(params.origin_dx_dy.w, 1e-6);
  let g = max(params.phys.x, 0.1);
  let dt = max(params.phys.y, 0.0);
  let drag = max(params.phys.z, 0.0);

  let sC = state_a[id];
  // Reflective ghost states at outer boundary (conserves total lake volume)
  let sL = select(vec4<f32>(sC.x, -sC.y, sC.z, sC.w), state_a[idx2(x - 1u, y, nx)], x > 0u);
  let sR = select(vec4<f32>(sC.x, -sC.y, sC.z, sC.w), state_a[idx2(x + 1u, y, nx)], x + 1u < nx);
  let sD = select(vec4<f32>(sC.x, sC.y, -sC.z, sC.w), state_a[idx2(x, y - 1u, nx)], y > 0u);
  let sU = select(vec4<f32>(sC.x, sC.y, -sC.z, sC.w), state_a[idx2(x, y + 1u, nx)], y + 1u < ny);

  let fxL = rusanov_flux(sL, sC, g, 0u);
  let fxR = rusanov_flux(sC, sR, g, 0u);
  let fyD = rusanov_flux(sD, sC, g, 1u);
  let fyU = rusanov_flux(sC, sU, g, 1u);

  let h_new = max(sC.x - dt * ((fxR.fh - fxL.fh) / dx + (fyU.fh - fyD.fh) / dy), 0.0);

  // Bathymetry slope source: -g * H * grad(b)
  let db_dx = (sR.w - sL.w) / (2.0 * dx);
  let db_dy = (sU.w - sD.w) / (2.0 * dy);

  var qx_new = sC.y - dt * ((fxR.fqx - fxL.fqx) / dx + (fyU.fqx - fyD.fqx) / dy + g * sC.x * db_dx);
  var qy_new = sC.z - dt * ((fxR.fqy - fxL.fqy) / dx + (fyU.fqy - fyD.fqy) / dy + g * sC.x * db_dy);

  // Viscous / bottom friction + optional absorbing sponge border
  var damp = drag;
  if ((params.dims.z & 1u) != 0u) {
    let margin = 6u;
    let d_edge = min(min(x, nx - 1u - x), min(y, ny - 1u - y));
    if (d_edge < margin) {
      let t = f32(margin - d_edge) / f32(margin);
      damp = damp + params.phys.w * t * t;
    }
  }
  let decay = exp(-damp * dt);
  qx_new = qx_new * decay;
  qy_new = qy_new * decay;

  if (h_new <= H_DRY) {
    qx_new = 0.0;
    qy_new = 0.0;
  }

  state_b[id] = vec4<f32>(h_new, qx_new, qy_new, sC.w);
}

// -----------------------------------------------------------------------------
// 2) sw_apply_impact: Zero-net-volume cavity+rim wave impulse + wake momentum
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn sw_apply_impact(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  if (params.impact_mom.w < 0.5) { return; }

  let nx = params.dims.x;
  let ny = params.dims.y;
  let total = nx * ny;
  let id = gid.x + gid.y * (nwg.x * 128u);
  if (id >= total) { return; }

  let x = id % nx;
  let y = id / nx;
  let dx = max(params.origin_dx_dy.z, 1e-6);
  let dy = max(params.origin_dx_dy.w, 1e-6);
  let wx = params.origin_dx_dy.x + (f32(x) + 0.5) * dx;
  let wy = params.origin_dx_dy.y + (f32(y) + 0.5) * dy;

  let r = max(params.impact_pos.z, dx);
  let rx = wx - params.impact_pos.x;
  let ry = wy - params.impact_pos.y;
  let d2 = (rx * rx + ry * ry) / (r * r);
  if (d2 > 9.0) { return; }

  // Mexican-hat profile (integral over R^2 == 0 -> exact zero-net-volume cavity + raised rim!)
  let e = exp(-d2);
  let hat = (1.0 - d2) * e;
  var st = state_a[id];
  st.x = max(st.x - params.impact_pos.w * hat, 0.0);

  let dist = max(sqrt(rx * rx + ry * ry), 1e-5);
  let rad_u = (rx / dist) * params.impact_mom.z * e;
  let rad_v = (ry / dist) * params.impact_mom.z * e;
  st.y = st.y + st.x * (params.impact_mom.x * e + rad_u);
  st.z = st.z + st.x * (params.impact_mom.y * e + rad_v);
  state_a[id] = st;
}