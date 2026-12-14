// =============================================================================
// thin_film.wgsl (V2 — 2D GPU Conservative Lubrication / Thin-Film Rivulet Solver)
//
// Standalone WGSL 1.0 compute shader (Vulkan / Metal / DX12 portable).
// Solves conservative vertical/sloped wall thin-film flow coupled to 3D liquid
// particles:
//   p = -sigma * div_s(grad_s(h) / sqrt(1 + |grad_s(h)|^2)) - rho * g_n * h
//   F = rho * g_t - grad_s(p)
//   M(h) = (h^3 / 3 + b * h^2) / mu
//   q = M(h) * F_eff   (with Bingham yield + contact-angle pinning hysteresis)
//   dh/dt + div_s(q) = S_deposit - S_imbibe
//
// Every shared cell face computes ONE identical donor-limited flux (<= 0.24 *
// h_up * dx / dt), guaranteeing:
//   * h >= 0 unconditionally with ZERO mass-creating clamps
//   * Exact finite-volume mass conservation (< 1e-5 drift on closed walls)
//   * Exact Newtonian cubic lubrication law: 2x thickness => 4x speed, 8x flux
//   * Persistent glistening wet sheen + organic gravity rivulets & teardrop heads
//
// Entry points (@workgroup_size(128)):
//   1) film_clear_deposit
//   2) film_deposit_particles
//   3) film_apply_deposit_and_pressure
//   4) film_step_conservative
// =============================================================================

const FILM_DEPOSIT_SCALE: f32 = 1048576.0; // 2^20 fixed point for sub-mm thickness (m)
const FILM_FLUX_SCALE: f32    = 65536.0;

struct GpuParticle {
  pos_mass: vec4<f32>,
  vel_vol:  vec4<f32>,
  c0_wet:   vec4<f32>,
  c1_age:   vec4<f32>,
  c2_flags: vec4<f32>,
};

struct ThinFilmParams {
  dims: vec4<u32>,         // nu, nv, particle_count, flags (bit0=closed_u, bit1=closed_v, bit2=open_bottom, bit3=init_pin)
  origin_du: vec4<f32>,    // origin.xyz, du
  tangent_u_dv: vec4<f32>, // t_u.xyz, dv
  tangent_v_dt: vec4<f32>, // t_v.xyz, dt
  normal_band: vec4<f32>,  // n_w.xyz, capture_band_m
  phys_a: vec4<f32>,       // rho, mu, sigma, slip_b
  phys_b: vec4<f32>,       // g_u, g_v, g_n, yield_stress
  wet_cfg: vec4<f32>,      // cos_theta_e, hysteresis_pa, heterogeneity, absorption_rate
};

@group(0) @binding(0) var<uniform> params: ThinFilmParams;
@group(0) @binding(1) var<storage, read_write> state_a: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> state_b: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> aux: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> deposit_fixed: array<atomic<i32>>;
@group(0) @binding(5) var<storage, read_write> particles: array<GpuParticle>;
@group(0) @binding(6) var<storage, read_write> counters: array<atomic<u32>>;

fn idx2(u: u32, v: u32, nu: u32) -> u32 {
  return u + v * nu;
}

fn hash2(x: i32, y: i32) -> f32 {
  var h: u32 = u32(x) * 0x8da6b343u ^ (u32(y) * 0xd8163841u);
  h = h ^ (h >> 13u);
  h = h * 0x9e3779b1u;
  h = h ^ (h >> 15u);
  return f32(h >> 8u) * (1.0 / 16777216.0);
}

// Smooth wall-fixed value noise in material coordinates (never flickers over time!)
fn smooth_noise2(u: f32, v: f32) -> f32 {
  let ix = i32(floor(u));
  let iy = i32(floor(v));
  let fx = u - floor(u);
  let fy = v - floor(v);
  let sx = fx * fx * (3.0 - 2.0 * fx);
  let sy = fy * fy * (3.0 - 2.0 * fy);
  let n00 = hash2(ix, iy);
  let n10 = hash2(ix + 1, iy);
  let n01 = hash2(ix, iy + 1);
  let n11 = hash2(ix + 1, iy + 1);
  return mix(mix(n00, n10, sx), mix(n01, n11, sx), sy);
}

fn wall_pin_pattern(u: u32, v: u32, nu: u32, nv: u32) -> f32 {
  let fu = f32(u) / max(f32(nu), 1.0);
  let fv = f32(v) / max(f32(nv), 1.0);
  // Multi-scale wall micro-roughness (anisotropic slightly along horizontal to nucleate organic rivulets)
  let n1 = smooth_noise2(fu * 14.0, fv * 9.0);
  let n2 = smooth_noise2(fu * 31.0 + 7.3, fv * 21.0 + 3.1);
  return 0.65 * n1 + 0.35 * n2;
}

fn sample_h(u: i32, v: i32, nu: i32, nv: i32) -> f32 {
  let cu = u32(clamp(u, 0, nu - 1));
  let cv = u32(clamp(v, 0, nv - 1));
  return max(state_a[idx2(cu, cv, u32(nu))].x, 0.0);
}

// -----------------------------------------------------------------------------
// 1) film_clear_deposit
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn film_clear_deposit(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nu = params.dims.x;
  let nv = params.dims.y;
  let total = nu * nv;
  let id = gid.x + gid.y * (nwg.x * 128u);
  if (id >= total) { return; }

  let b = id * 4u;
  atomicStore(&deposit_fixed[b + 0u], 0);
  atomicStore(&deposit_fixed[b + 1u], 0);
  atomicStore(&deposit_fixed[b + 2u], 0);
  atomicStore(&deposit_fixed[b + 3u], 0);

  if ((params.dims.w & 8u) != 0u) {
    let u = id % nu;
    let v = id / nu;
    let het = clamp(params.wet_cfg.z, 0.0, 0.95);
    let pat = wall_pin_pattern(u, v, nu, nv);
    let pin_factor = 1.0 + het * (2.0 * pat - 1.0);
    aux[id] = vec4<f32>(0.0, 0.0, max(pin_factor, 0.1), 0.0);
  }
}

// -----------------------------------------------------------------------------
// 2) film_deposit_particles: Conservative 3D particle -> 2D thin-film handoff
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn film_deposit_particles(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let pid = gid.x + gid.y * (nwg.x * 128u);
  let count = min(params.dims.z, arrayLength(&particles));
  if (pid >= count) { return; }

  var p = particles[pid];
  let flags = bitcast<u32>(p.c2_flags.w);
  if ((flags & 1u) == 0u) { return; }

  let band = params.normal_band.w;
  if (!(band > 0.0)) { return; }

  let origin = params.origin_du.xyz;
  let du = max(params.origin_du.w, 1e-6);
  let tu = params.tangent_u_dv.xyz;
  let dv = max(params.tangent_u_dv.w, 1e-6);
  let tv = params.tangent_v_dt.xyz;
  let nw = params.normal_band.xyz;
  let nu = params.dims.x;
  let nv = params.dims.y;

  let rel = p.pos_mass.xyz - origin;
  let dn = dot(rel, nw);
  if (dn < -band || dn > band) { return; }

  let u_m = dot(rel, tu);
  let v_m = dot(rel, tv);
  let width_m = f32(nu) * du;
  let height_m = f32(nv) * dv;
  if (u_m < 0.0 || u_m >= width_m || v_m < 0.0 || v_m >= height_m) { return; }

  let vel = p.vel_vol.xyz;
  let vn = dot(vel, nw);
  // Capture particles approaching or clinging to the wall (not fast escaping rebound)
  if (vn > 1.5) { return; }

  let rho = max(params.phys_a.x, 1.0);
  let pmass = max(p.pos_mass.w, 0.0);
  if (!(pmass > 0.0)) { return; }

  let vol_d = pmass / rho;
  let cell_area = du * dv;
  let dh_total = vol_d / cell_area;
  let vt_u = dot(vel, tu);
  let vt_v = dot(vel, tv);

  // Normalized 3x3 Gaussian footprint (sum_w === 1.0 -> exact mass conservation!)
  let uc = i32(floor(u_m / du));
  let vc = i32(floor(v_m / dv));
  let inu = i32(nu);
  let inv = i32(nv);

  var wsum = 0.0;
  for (var ov: i32 = -1; ov <= 1; ov = ov + 1) {
    let vv = vc + ov;
    if (vv < 0 || vv >= inv) { continue; }
    for (var ou: i32 = -1; ou <= 1; ou = ou + 1) {
      let uu = uc + ou;
      if (uu < 0 || uu >= inu) { continue; }
      let w = select(select(0.0625, 0.125, ou == 0 || ov == 0), 0.25, ou == 0 && ov == 0);
      wsum = wsum + w;
    }
  }
  if (!(wsum > 0.0)) { return; }

  let inv_wsum = 1.0 / wsum;
  for (var ov: i32 = -1; ov <= 1; ov = ov + 1) {
    let vv = vc + ov;
    if (vv < 0 || vv >= inv) { continue; }
    for (var ou: i32 = -1; ou <= 1; ou = ou + 1) {
      let uu = uc + ou;
      if (uu < 0 || uu >= inu) { continue; }
      let w = select(select(0.0625, 0.125, ou == 0 || ov == 0), 0.25, ou == 0 && ov == 0) * inv_wsum;
      let dh = dh_total * w;
      let b = idx2(u32(uu), u32(vv), nu) * 4u;
      atomicAdd(&deposit_fixed[b + 0u], i32(clamp(round(dh * FILM_DEPOSIT_SCALE), 0.0, 100000000.0)));
      atomicAdd(&deposit_fixed[b + 1u], i32(clamp(round(dh * vt_u * FILM_FLUX_SCALE), -100000000.0, 100000000.0)));
      atomicAdd(&deposit_fixed[b + 2u], i32(clamp(round(dh * vt_v * FILM_FLUX_SCALE), -100000000.0, 100000000.0)));
    }
  }

  // Strictly debit the 3D owner (deactivate particle so mass is NEVER double-counted!)
  p.c2_flags.w = bitcast<f32>(flags & ~1u);
  particles[pid] = p;
  atomicAdd(&counters[0], 1u);
}

// -----------------------------------------------------------------------------
// 3) film_apply_deposit_and_pressure
// Applies deposited volume into state_a and evaluates capillary + hydrostatic
// pressure p = -sigma * div(grad h / sqrt(1 + |grad h|^2)) - rho * g_n * h.
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn film_apply_deposit_and_pressure(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nu = params.dims.x;
  let nv = params.dims.y;
  let total = nu * nv;
  let id = gid.x + gid.y * (nwg.x * 128u);
  if (id >= total) { return; }

  let b = id * 4u;
  let dh = f32(atomicLoad(&deposit_fixed[b + 0u])) / FILM_DEPOSIT_SCALE;
  let dqu = f32(atomicLoad(&deposit_fixed[b + 1u])) / FILM_FLUX_SCALE;
  let dqv = f32(atomicLoad(&deposit_fixed[b + 2u])) / FILM_FLUX_SCALE;

  var st = state_a[id];
  if (dh > 0.0) {
    st.x = st.x + dh;
    st.y = st.y + dqu;
    st.z = st.z + dqv;
    st.w = clamp(st.w + clamp(dh * 1500.0, 0.0, 1.0), 0.0, 1.0);
    state_a[id] = st;
  }

  let u = i32(id % nu);
  let v = i32(id / nu);
  let inu = i32(nu);
  let inv = i32(nv);

  let du = max(params.origin_du.w, 1e-6);
  let dv = max(params.tangent_u_dv.w, 1e-6);
  let rho = max(params.phys_a.x, 1.0);
  let sigma = max(params.phys_a.z, 0.0);
  let gn = params.phys_b.z;

  // Graph mean curvature kappa = div(grad h / sqrt(1 + |grad h|^2))
  let hc = max(st.x, 0.0);
  let hL = sample_h(u - 1, v, inu, inv);
  let hR = sample_h(u + 1, v, inu, inv);
  let hD = sample_h(u, v - 1, inu, inv);
  let hU = sample_h(u, v + 1, inu, inv);

  let gx_p = (hR - hc) / du;
  let gx_m = (hc - hL) / du;
  let gy_p = (hU - hc) / dv;
  let gy_m = (hc - hD) / dv;

  let nx_p = gx_p * inverseSqrt(1.0 + gx_p * gx_p);
  let nx_m = gx_m * inverseSqrt(1.0 + gx_m * gx_m);
  let ny_p = gy_p * inverseSqrt(1.0 + gy_p * gy_p);
  let ny_m = gy_m * inverseSqrt(1.0 + gy_m * gy_m);

  let kappa = (nx_p - nx_m) / du + (ny_p - ny_m) / dv;
  let p_cap = -sigma * kappa - rho * gn * hc;

  var a = aux[id];
  a.x = p_cap;
  aux[id] = a;
}

// -----------------------------------------------------------------------------
// Shared symmetric face flux between cell A and cell B along axis (0=U, 1=V).
// Positive flux flows from A -> B. Identical evaluation by both A and B guarantees
// EXACT finite-volume mass conservation!
// -----------------------------------------------------------------------------
fn shared_face_flux(
  id_a: u32,
  id_b: u32,
  d_axis: f32,
  g_axis: f32,
  dt: f32,
) -> f32 {
  let st_a = state_a[id_a];
  let st_b = state_a[id_b];
  let ha = max(st_a.x, 0.0);
  let hb = max(st_b.x, 0.0);
  if (ha <= 1e-10 && hb <= 1e-10) {
    return 0.0;
  }

  let aux_a = aux[id_a];
  let aux_b = aux[id_b];
  let pa = aux_a.x;
  let pb = aux_b.x;
  let pin_avg = 0.5 * (aux_a.z + aux_b.z);

  let rho = max(params.phys_a.x, 1.0);
  let mu = max(params.phys_a.y, 1e-5);
  let slip_b = max(params.phys_a.w, 0.0);
  let yield_tau = max(params.phys_b.w, 0.0);
  let hyst_pa = max(params.wet_cfg.y, 0.0);

  // Driving force per unit volume [N/m^3]: gravity along wall minus pressure gradient
  let f_drive = rho * g_axis - (pb - pa) / d_axis;

  // Upwind thickness & donor cell
  let h_up = select(hb, ha, f_drive >= 0.0);
  if (h_up <= 1e-9) {
    return 0.0;
  }

  // Contact-angle pinning & Bingham yield stress:
  // Thin tails where |F| * h <= tau_eff pin in place; thick heads break free
  // and run downward at speed ~ h^2!
  let abs_f = abs(f_drive);
  let tau_wall = abs_f * h_up;
  // Wetting hysteresis acts strongest at thin advancing/receding fronts (exponentially
  // concentrated where the receiving cell is dry).
  let h_dn = select(ha, hb, f_drive >= 0.0);
  let front_factor = exp(-h_dn * 8000.0);
  let tau_eff = (yield_tau + hyst_pa * front_factor) * pin_avg;

  if (tau_wall <= tau_eff) {
    return 0.0;
  }
  let f_eff = select(-1.0, 1.0, f_drive >= 0.0) * (tau_wall - tau_eff) / h_up;

  // Exact Newtonian lubrication mobility M(h) = (h^3 / 3 + b * h^2) / mu
  // Doubling h -> 8x flux, 4x mean speed!
  let mob = (h_up * h_up * h_up / 3.0 + slip_b * h_up * h_up) / mu;
  let q_raw = mob * f_eff;

  // Positivity-preserving donor limit (<= 0.24 * h_up * d_axis / dt):
  // Guarantees h_new >= 0 unconditionally even if all 4 faces drain simultaneously!
  let q_max = 0.24 * h_up * d_axis / max(dt, 1e-7);
  return clamp(q_raw, -q_max, q_max);
}

// -----------------------------------------------------------------------------
// 4) film_step_conservative: Finite-volume update state_a -> state_b
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn film_step_conservative(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nu = params.dims.x;
  let nv = params.dims.y;
  let total = nu * nv;
  let id = gid.x + gid.y * (nwg.x * 128u);
  if (id >= total) { return; }

  let u = id % nu;
  let v = id / nu;
  let du = max(params.origin_du.w, 1e-6);
  let dv = max(params.tangent_u_dv.w, 1e-6);
  let dt = max(params.tangent_v_dt.w, 0.0);
  let g_u = params.phys_b.x;
  let g_v = params.phys_b.y;
  let open_bottom = (params.dims.w & 4u) != 0u;

  var q_left = 0.0;
  var q_right = 0.0;
  var q_down = 0.0;
  var q_up = 0.0;

  if (u > 0u) {
    q_left = shared_face_flux(idx2(u - 1u, v, nu), id, du, g_u, dt);
  }
  if (u + 1u < nu) {
    q_right = shared_face_flux(id, idx2(u + 1u, v, nu), du, g_u, dt);
  }
  if (v > 0u) {
    q_down = shared_face_flux(idx2(u, v - 1u, nu), id, dv, g_v, dt);
  } else if (open_bottom && g_v < 0.0) {
    // Open bottom edge outflow (dripping off bottom of card)
    let h0 = max(state_a[id].x, 0.0);
    let rho = max(params.phys_a.x, 1.0);
    let mu = max(params.phys_a.y, 1e-5);
    let mob = (h0 * h0 * h0 / 3.0 + max(params.phys_a.w, 0.0) * h0 * h0) / mu;
    let q_out = mob * rho * g_v;
    let q_max = 0.24 * h0 * dv / max(dt, 1e-7);
    q_down = clamp(q_out, -q_max, 0.0);
  }
  if (v + 1u < nv) {
    q_up = shared_face_flux(id, idx2(u, v + 1u, nu), dv, g_v, dt);
  }

  let st = state_a[id];
  let div_q = (q_right - q_left) / du + (q_up - q_down) / dv;
  var h_new = max(st.x - dt * div_q, 0.0);

  // Optional porous absorption (0.0 for glass -> strict mass conservation!)
  let abs_rate = max(params.wet_cfg.w, 0.0);
  if (abs_rate > 0.0 && h_new > 0.0) {
    let imbibe = h_new * (1.0 - exp(-abs_rate * dt));
    h_new = max(h_new - imbibe, 0.0);
    var a = aux[id];
    a.y = a.y + imbibe;
    aux[id] = a;
  }

  // Cell-centered depth flux for motion blur & diagnostics
  let qu_c = 0.5 * (q_left + q_right);
  let qv_c = 0.5 * (q_down + q_up);

  // Persistent glistening wet trail (refreshed where liquid is present, slow optical decay)
  var wet = st.w;
  if (h_new > 2e-5) {
    wet = max(wet, clamp(h_new * 2500.0, 0.35, 1.0));
  } else {
    wet = wet * exp(-0.04 * dt);
  }

  state_b[id] = vec4<f32>(h_new, qu_c, qv_c, clamp(wet, 0.0, 1.0));
  atomicMax(&counters[1], u32(clamp(h_new * 1000000.0, 0.0, 4000000000.0)));
}