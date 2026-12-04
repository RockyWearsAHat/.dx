// dx's own 3D viewer for a `::model` block: a binary glTF (GLB) drawn with WebGL, orbited by dragging and zoomed by
// the wheel. It is dx's code, never the document's: the document supplies only the model's bytes (window.DX_MODEL, a
// data: URI), and the frame it runs in is sandboxed to scripts alone (an opaque origin: it cannot reach this page,
// the network or storage). What it draws: every mesh of the default scene, each node's transform applied, the
// material's base colour, lit by one light from the viewer. A model it cannot read says why in the frame.
(function () {
  "use strict";
  var canvas = document.getElementById("c"), note = document.getElementById("n");
  function fail(why) { note.textContent = why; note.style.display = "block"; }
  var gl = canvas.getContext("webgl", { antialias: true, preserveDrawingBuffer: true });
  if (!gl) return fail("this browser draws no WebGL, so the model cannot be shown here");
  var uint32 = gl.getExtension("OES_element_index_uint");

  // ---- the GLB: a JSON chunk and a binary chunk (glTF 2.0, section "Binary glTF Layout") ----
  function bytesOf(uri) {
    var b64 = uri.slice(uri.indexOf(",") + 1), raw = atob(b64), out = new Uint8Array(raw.length);
    for (var i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
    return out.buffer;
  }
  function readGlb(buf) {
    var dv = new DataView(buf);
    if (dv.getUint32(0, true) !== 0x46546c67) throw "not a GLB file";
    var at = 12, json = null, bin = null;
    while (at < buf.byteLength) {
      var len = dv.getUint32(at, true), type = dv.getUint32(at + 4, true);
      if (type === 0x4e4f534a) json = JSON.parse(new TextDecoder().decode(new Uint8Array(buf, at + 8, len)));
      else if (type === 0x004e4942) bin = buf.slice(at + 8, at + 8 + len);
      at += 8 + len;
    }
    if (!json) throw "the GLB has no JSON chunk";
    return { json: json, bin: bin };
  }
  var SIZE = { SCALAR: 1, VEC2: 2, VEC3: 3, VEC4: 4, MAT4: 16 };
  function accessor(g, i) {
    var a = g.json.accessors[i], v = g.json.bufferViews[a.bufferView], n = a.count * SIZE[a.type];
    var off = (v.byteOffset || 0) + (a.byteOffset || 0);
    var T = { 5126: Float32Array, 5125: Uint32Array, 5123: Uint16Array, 5121: Uint8Array }[a.componentType];
    if (!T) throw "an accessor of component type " + a.componentType;
    if (v.byteStride && v.byteStride !== SIZE[a.type] * T.BYTES_PER_ELEMENT) throw "an interleaved buffer";
    return new T(g.bin.slice(off, off + n * T.BYTES_PER_ELEMENT));
  }

  // ---- 4x4 matrices, column-major as WebGL and glTF keep them ----
  function mul(a, b) {
    var o = new Float32Array(16);
    for (var c = 0; c < 4; c++) for (var r = 0; r < 4; r++)
      o[c * 4 + r] = a[r] * b[c * 4] + a[4 + r] * b[c * 4 + 1] + a[8 + r] * b[c * 4 + 2] + a[12 + r] * b[c * 4 + 3];
    return o;
  }
  function trs(n) {
    if (n.matrix) return new Float32Array(n.matrix);
    var t = n.translation || [0, 0, 0], q = n.rotation || [0, 0, 0, 1], s = n.scale || [1, 1, 1];
    var x = q[0], y = q[1], z = q[2], w = q[3];
    return new Float32Array([
      (1 - 2 * (y * y + z * z)) * s[0], 2 * (x * y + z * w) * s[0], 2 * (x * z - y * w) * s[0], 0,
      2 * (x * y - z * w) * s[1], (1 - 2 * (x * x + z * z)) * s[1], 2 * (y * z + x * w) * s[1], 0,
      2 * (x * z + y * w) * s[2], 2 * (y * z - x * w) * s[2], (1 - 2 * (x * x + y * y)) * s[2], 0,
      t[0], t[1], t[2], 1]);
  }
  function perspective(fov, aspect, near, far) {
    var f = 1 / Math.tan(fov / 2), nf = 1 / (near - far);
    return new Float32Array([f / aspect, 0, 0, 0, 0, f, 0, 0, 0, 0, (far + near) * nf, -1, 0, 0, 2 * far * near * nf, 0]);
  }
  function lookAt(eye, at) {
    var z = norm([eye[0] - at[0], eye[1] - at[1], eye[2] - at[2]]), x = norm(cross([0, 1, 0], z)), y = cross(z, x);
    return new Float32Array([x[0], y[0], z[0], 0, x[1], y[1], z[1], 0, x[2], y[2], z[2], 0,
      -dot(x, eye), -dot(y, eye), -dot(z, eye), 1]);
  }
  function cross(a, b) { return [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]; }
  function dot(a, b) { return a[0] * b[0] + a[1] * b[1] + a[2] * b[2]; }
  function norm(a) { var l = Math.sqrt(dot(a, a)) || 1; return [a[0] / l, a[1] / l, a[2] / l]; }

  // ---- the shader: base colour, lit from the viewer's direction, normals from the model or the faces ----
  function shader(type, src) {
    var s = gl.createShader(type); gl.shaderSource(s, src); gl.compileShader(s); return s;
  }
  var prog = gl.createProgram();
  gl.attachShader(prog, shader(gl.VERTEX_SHADER,
    "attribute vec3 p; attribute vec3 n; uniform mat4 m, v, pr; varying vec3 vn;" +
    "void main(){ vn = mat3(v * m) * n; gl_Position = pr * v * m * vec4(p, 1.0); }"));
  gl.attachShader(prog, shader(gl.FRAGMENT_SHADER,
    "precision mediump float; varying vec3 vn; uniform vec4 col;" +
    "void main(){ float l = abs(normalize(vn).z); gl_FragColor = vec4(col.rgb * (0.25 + 0.75 * l), col.a); }"));
  gl.linkProgram(prog);
  gl.useProgram(prog);
  var loc = { p: gl.getAttribLocation(prog, "p"), n: gl.getAttribLocation(prog, "n"), m: gl.getUniformLocation(prog, "m"),
    v: gl.getUniformLocation(prog, "v"), pr: gl.getUniformLocation(prog, "pr"), col: gl.getUniformLocation(prog, "col") };

  // flat normals for a primitive that has none: each triangle's own
  function faceNormals(pos, idx) {
    var count = idx ? idx.length : pos.length / 3, outP = new Float32Array(count * 3), outN = new Float32Array(count * 3);
    for (var t = 0; t + 2 < count; t += 3) {
      var v = [];
      for (var k = 0; k < 3; k++) { var i = idx ? idx[t + k] : t + k; v.push([pos[3 * i], pos[3 * i + 1], pos[3 * i + 2]]); }
      var nrm = norm(cross([v[1][0] - v[0][0], v[1][1] - v[0][1], v[1][2] - v[0][2]], [v[2][0] - v[0][0], v[2][1] - v[0][1], v[2][2] - v[0][2]]));
      for (k = 0; k < 3; k++) outP.set(v[k], 3 * (t + k)), outN.set(nrm, 3 * (t + k));
    }
    return { pos: outP, nrm: outN };
  }

  var draws = [], lo = [Infinity, Infinity, Infinity], hi = [-Infinity, -Infinity, -Infinity];
  function buffer(data, target) {
    var b = gl.createBuffer(); gl.bindBuffer(target, b); gl.bufferData(target, data, gl.STATIC_DRAW); return b;
  }
  function addMesh(g, mesh, world) {
    mesh.primitives.forEach(function (prim) {
      if (prim.mode !== undefined && prim.mode !== 4) return; // triangles only
      var pos = accessor(g, prim.attributes.POSITION), idx = prim.indices !== undefined ? accessor(g, prim.indices) : null;
      var nrm = prim.attributes.NORMAL !== undefined ? accessor(g, prim.attributes.NORMAL) : null;
      if (!nrm) { var f = faceNormals(pos, idx); pos = f.pos; nrm = f.nrm; idx = null; }
      if (idx instanceof Uint32Array && !uint32) idx = new Uint16Array(idx); // (a model past 65,535 points then draws wrongly)
      for (var i = 0; i < pos.length; i += 3) {
        var w = [0, 1, 2].map(function (r) { return world[r] * pos[i] + world[4 + r] * pos[i + 1] + world[8 + r] * pos[i + 2] + world[12 + r]; });
        for (var k = 0; k < 3; k++) lo[k] = Math.min(lo[k], w[k]), hi[k] = Math.max(hi[k], w[k]);
      }
      var mat = prim.material !== undefined ? g.json.materials[prim.material] : null;
      var col = (mat && mat.pbrMetallicRoughness && mat.pbrMetallicRoughness.baseColorFactor) || [0.8, 0.8, 0.8, 1];
      draws.push({ m: world, col: col, p: buffer(pos, gl.ARRAY_BUFFER), n: buffer(nrm, gl.ARRAY_BUFFER),
        i: idx ? buffer(idx, gl.ELEMENT_ARRAY_BUFFER) : null, count: idx ? idx.length : pos.length / 3,
        type: idx instanceof Uint32Array ? gl.UNSIGNED_INT : idx instanceof Uint8Array ? gl.UNSIGNED_BYTE : gl.UNSIGNED_SHORT });
    });
  }
  function walk(g, i, parent) {
    var n = g.json.nodes[i], world = mul(parent, trs(n));
    if (n.mesh !== undefined) addMesh(g, g.json.meshes[n.mesh], world);
    (n.children || []).forEach(function (c) { walk(g, c, world); });
  }
  try {
    var g = readGlb(bytesOf(window.DX_MODEL));
    var scene = g.json.scenes ? g.json.scenes[g.json.scene || 0] : { nodes: g.json.nodes.map(function (_, i) { return i; }) };
    var id = new Float32Array([1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1]);
    scene.nodes.forEach(function (i) { walk(g, i, id); });
  } catch (e) { return fail("the model cannot be read: " + e); }
  if (!draws.length) return fail("the model has no triangles to draw");

  // ---- the view: orbit around the model's centre, at a distance that frames it ----
  var centre = [0, 1, 2].map(function (k) { return (lo[k] + hi[k]) / 2; });
  var radius = Math.max(1e-6, Math.sqrt([0, 1, 2].reduce(function (s, k) { return s + Math.pow(hi[k] - lo[k], 2); }, 0)) / 2);
  var yaw = 0.8, pitch = 0.45, dist = radius / Math.sin(Math.PI / 8), moved = false;
  function draw() {
    var w = canvas.clientWidth, h = canvas.clientHeight;
    if (canvas.width !== w || canvas.height !== h) canvas.width = w, canvas.height = h;
    gl.viewport(0, 0, w, h);
    gl.clearColor(0.16, 0.17, 0.19, 1); gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT); gl.enable(gl.DEPTH_TEST);
    var eye = [centre[0] + dist * Math.cos(pitch) * Math.sin(yaw), centre[1] + dist * Math.sin(pitch), centre[2] + dist * Math.cos(pitch) * Math.cos(yaw)];
    gl.uniformMatrix4fv(loc.v, false, lookAt(eye, centre));
    gl.uniformMatrix4fv(loc.pr, false, perspective(Math.PI / 4, w / Math.max(h, 1), radius / 100, dist + radius * 4));
    draws.forEach(function (d) {
      gl.uniformMatrix4fv(loc.m, false, d.m); gl.uniform4fv(loc.col, d.col);
      gl.bindBuffer(gl.ARRAY_BUFFER, d.p); gl.enableVertexAttribArray(loc.p); gl.vertexAttribPointer(loc.p, 3, gl.FLOAT, false, 0, 0);
      gl.bindBuffer(gl.ARRAY_BUFFER, d.n); gl.enableVertexAttribArray(loc.n); gl.vertexAttribPointer(loc.n, 3, gl.FLOAT, false, 0, 0);
      if (d.i) gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, d.i), gl.drawElements(gl.TRIANGLES, d.count, d.type, 0);
      else gl.drawArrays(gl.TRIANGLES, 0, d.count);
    });
  }
  var drag = null;
  canvas.addEventListener("pointerdown", function (e) { drag = [e.clientX, e.clientY]; moved = true; canvas.setPointerCapture(e.pointerId); });
  canvas.addEventListener("pointermove", function (e) {
    if (!drag) return;
    yaw -= (e.clientX - drag[0]) * 0.01; pitch = Math.max(-1.5, Math.min(1.5, pitch + (e.clientY - drag[1]) * 0.01));
    drag = [e.clientX, e.clientY]; draw();
  });
  canvas.addEventListener("pointerup", function () { drag = null; });
  canvas.addEventListener("wheel", function (e) { e.preventDefault(); moved = true; dist *= Math.exp(e.deltaY * 0.001); draw(); }, { passive: false });
  // a slow turn until the reader takes hold of it, so a still page shows the model from its first angle
  (function spin() { if (moved) return; yaw += 0.004; draw(); requestAnimationFrame(spin); })();
  draw();
})();
