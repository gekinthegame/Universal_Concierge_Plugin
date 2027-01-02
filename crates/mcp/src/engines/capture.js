// Concierge deterministic STREAMING renderer. On Save/Publish the Studio asks this frame
// to render the FULL animation (window.__duration seconds) to a real video, frame-by-frame,
// offline. WebCodecs + the bundled WebM muxer in streaming mode emit encoded chunks as
// they're produced; each is streamed to disk (bounded memory, no whole-file buffer) — so a
// 30-minute movie has no time or size limit. No ffmpeg, no Record button. Falls back to a
// short real-time capture if WebCodecs is unavailable.
(function () {
  function send(extra, transfer) { try { parent.postMessage(Object.assign({ concierge: 'capture' }, extra), '*', transfer || []); } catch (e) {} }
  var ackResolve = null;
  window.addEventListener('message', function (e) {
    if (e.data && e.data.concierge === 'chunk-ack' && ackResolve) { var r = ackResolve; ackResolve = null; r(); }
  });
  function pushChunk(buf, position) {
    var ack = new Promise(function (r) { ackResolve = r; });
    send({ phase: 'chunk', position: position, buf: buf }, [buf]);
    return ack;   // backpressure: wait until the Studio has written this chunk to disk
  }

  async function renderStreaming(canvas, durationSec, fps) {
    if (typeof VideoEncoder === 'undefined' || !window.WebMMuxer) return false;
    var w = canvas.width, h = canvas.height;
    // Blit each frame onto a 2D scratch canvas before encoding. A WebGL/Three.js canvas
    // (without preserveDrawingBuffer) is cleared after compositing, so new VideoFrame(canvas)
    // captures BLANK 3D. Drawing the source onto a 2D canvas synchronously — right after
    // __seek renders, before the browser clears the buffer — captures it correctly for BOTH
    // WebGL and 2D (the 2D-source case is just a cheap copy).
    var scratch = document.createElement('canvas');
    scratch.width = w; scratch.height = h;
    var sctx = scratch.getContext('2d');
    var queue = [];
    var muxer = new WebMMuxer.Muxer({
      target: new WebMMuxer.StreamTarget({
        chunked: true,
        chunkSize: 4 * 1024 * 1024,
        onData: function (data, position) { queue.push({ buf: data.slice().buffer, position: position }); }
      }),
      video: { codec: 'V_VP9', width: w, height: h, frameRate: fps },
      streaming: true
    });
    var encoder = new VideoEncoder({ output: function (c, m) { muxer.addVideoChunk(c, m); }, error: function (err) { console.error(err); } });
    encoder.configure({ codec: 'vp09.00.10.08', width: w, height: h, framerate: fps, bitrate: 8000000 });
    async function drain() { while (queue.length) { var c = queue.shift(); await pushChunk(c.buf, c.position); } }

    if (typeof window.__beginRender === 'function') window.__beginRender();
    var total = Math.max(1, Math.round(durationSec * fps));
    for (var f = 0; f < total; f++) {
      var t = f / fps;
      if (typeof window.__seek === 'function') window.__seek(t);
      sctx.drawImage(canvas, 0, 0, w, h);
      var vf = new VideoFrame(scratch, { timestamp: Math.round(t * 1e6), duration: Math.round(1e6 / fps) });
      encoder.encode(vf, { keyFrame: f % (fps * 2) === 0 });
      vf.close();
      if (encoder.encodeQueueSize > 8) await new Promise(function (r) { setTimeout(r, 0); });
      if (queue.length) await drain();
      if (f % fps === 0) send({ phase: 'render', frame: f, total: total });
    }
    await encoder.flush();
    muxer.finalize();
    await drain();
    if (typeof window.__endRender === 'function') window.__endRender();
    return true;
  }

  async function renderRealtime(canvas, durationSec) {
    if (!canvas.captureStream || typeof MediaRecorder === 'undefined') return false;
    var chunks = [];
    var rec = new MediaRecorder(canvas.captureStream(30), { mimeType: 'video/webm' });
    rec.ondataavailable = function (ev) { if (ev.data && ev.data.size) chunks.push(ev.data); };
    var stopped = new Promise(function (r) { rec.onstop = r; });
    rec.start();
    await new Promise(function (r) { setTimeout(r, Math.min(durationSec, 120) * 1000); });
    rec.stop();
    await stopped;
    var buf = await new Blob(chunks, { type: 'video/webm' }).arrayBuffer();
    await pushChunk(buf, 0);
    return true;
  }

  window.addEventListener('message', async function (e) {
    var msg = e.data || {};
    if (msg.concierge !== 'record') return;
    // Prefer an explicit author hint, then the scaffold's #stage, then any canvas — so a
    // Three.js scene that renders into #stage is captured, not an empty 2D canvas.
    var canvas = window.__canvas || document.querySelector('#stage') || document.querySelector('canvas');
    if (!canvas) { send({ phase: 'done', ok: false }); return; }
    var fps = window.__fps || 30;
    var dur = Math.max(0.2, window.__duration || (msg.ms ? msg.ms / 1000 : 4));
    var ok = false;
    try { ok = await renderStreaming(canvas, dur, fps); } catch (err) { console.error(err); }
    if (!ok) { try { ok = await renderRealtime(canvas, dur); } catch (e2) {} }
    send({ phase: 'done', ok: ok });
  });
})();
