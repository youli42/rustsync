// Card cache and inspector requests belong to one file browser.
export function wavPreview(bytes, withPlayer = true) {
  const view = new DataView(bytes);
  const rate = view.getUint32(24, true);
  const count = view.getUint32(40, true) / 2;
  const seconds = count / (rate * view.getUint16(22, true));
  const peaks = Array(48).fill(0);
  for (let i = 0; i < count; i++) {
    const bucket = Math.floor(i * peaks.length / count);
    peaks[bucket] = Math.max(peaks[bucket], Math.abs(view.getInt16(44 + i * 2, true)));
  }
  const peak = Math.max(1, ...peaks);
  return {
    audio: { duration: seconds.toFixed(1) + ' 秒', codec: 'PCM 16 bit', sampleRate: rate + ' Hz',
      peaks: peaks.map(value => Math.max(3, Math.round(value * 100 / peak))) },
    url: withPlayer ? URL.createObjectURL(new Blob([bytes], { type: 'audio/wav' })) : null,
  };
}

function jpeg(canvas) {
  return new Promise((resolve, reject) => canvas.toBlob(blob => blob ? resolve(blob) : reject(), 'image/jpeg', .85));
}

function waveform(bytes) {
  const { audio } = wavPreview(bytes, false);
  const canvas = document.createElement('canvas');
  canvas.width = 288;
  canvas.height = 160;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#171f30';
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = '#fb923c';
  audio.peaks.forEach((peak, i) => {
    const height = Math.round(peak * 1.2);
    ctx.fillRect(1 + i * 6, (canvas.height - height) / 2, 4, height);
  });
  return jpeg(canvas);
}

async function videoCover(bytes, ext) {
  const data = new Uint8Array(bytes);
  if (data[0] === 0xff && data[1] === 0xd8) return new Blob([data], { type: 'image/jpeg' });
  if (data[0] === 0x89 && data[1] === 0x50) return new Blob([data], { type: 'image/png' });
  // The web service returns a size-limited local video instead of an OS thumbnail.
  const type = ({ mov: 'quicktime', m4v: 'mp4', mkv: 'x-matroska', '3gp': '3gpp' })[ext] || ext;
  const url = URL.createObjectURL(new Blob([data], { type: 'video/' + type }));
  const video = document.createElement('video');
  video.muted = true;
  video.playsInline = true;
  let timer;
  try {
    await new Promise((resolve, reject) => {
      timer = setTimeout(reject, 10000);
      video.onerror = reject;
      video.onloadedmetadata = () => {
        if (Number.isFinite(video.duration) && video.duration > 0) video.currentTime = Math.min(1, video.duration / 4);
      };
      video.onloadeddata = () => { if (!video.seeking) resolve(); };
      video.onseeked = resolve;
      video.src = url;
      video.load();
    });
    const canvas = document.createElement('canvas');
    const scale = Math.min(1, 512 / Math.max(video.videoWidth, video.videoHeight));
    canvas.width = Math.max(1, Math.round(video.videoWidth * scale));
    canvas.height = Math.max(1, Math.round(video.videoHeight * scale));
    canvas.getContext('2d').drawImage(video, 0, 0, canvas.width, canvas.height);
    return jpeg(canvas);
  } finally {
    clearTimeout(timer);
    video.removeAttribute('src');
    video.load();
    URL.revokeObjectURL(url);
  }
}

export function createPreviews({state, byId, invoke, findItemAcrossRepos, cardVersion, drawInspector}) {
  const previews = new Map();
  const pendingPreviews = new Map();
  let previewEpoch = 0;
  let inspectedPreview = null;
  const cardCache = new Map();
  const queuedCards = new Set();
  let activeCardRequests = 0;

  function showCardImage(img, url) {
    if (url && img.isConnected) {
      img.onload = () => { img.hidden = false; };
      img.src = url;
    }
  }

  const cardObserver = new IntersectionObserver(changes => {
    for (const { target, isIntersecting } of changes) {
      if (!isIntersecting) {
        queuedCards.delete(target);
        continue;
      }
      queuedCards.add(target);
    }
    requestCardImages();
  }, { rootMargin: '120px' });

  function observeCardThumbnails(container) {
    cardObserver.disconnect();
    queuedCards.clear();
    // A hidden image has no layout box, so observe the visible preview frame until it enters view.
    container.querySelectorAll('[data-card-thumbnail]').forEach(img => !img.src && !img.dataset.loading && cardObserver.observe(img.parentElement));
  }

  function requestCardImages() {
    while (activeCardRequests < 4 && queuedCards.size) {
      const frame = queuedCards.values().next().value;
      queuedCards.delete(frame);
      cardObserver.unobserve(frame);
      if (!frame.isConnected) continue;
      const img = frame.querySelector('[data-card-thumbnail]');
      if (!img) continue;
      const found = findItemAcrossRepos(img.dataset.cardThumbnail);
      if (!found?.item.previewType) continue;
      const { repo, item } = found;
      const key = item.id + '/' + cardVersion(item);
      if (cardCache.has(key)) {
        const cached = cardCache.get(key);
        cardCache.delete(key);
        cardCache.set(key, cached);
        showCardImage(img, cached);
        continue;
      }
      img.dataset.loading = 'true';
      activeCardRequests += 1;
      void cardBlob(repo, item).then(blob => {
        const url = URL.createObjectURL(blob);
        if (cardCache.has(key)) URL.revokeObjectURL(cardCache.get(key));
        cardCache.set(key, url);
        if (cardCache.size > 96) {
          const oldest = cardCache.keys().next().value;
          URL.revokeObjectURL(cardCache.get(oldest));
          cardCache.delete(oldest);
        }
        showCardImage(img, url);
      }).catch(() => {
        // Avoid decoding broken media again on every transfer progress update.
        if (cardCache.size < 96 && !cardCache.has(key)) cardCache.set(key, null);
      }).finally(() => {
        delete img.dataset.loading;
        activeCardRequests -= 1;
        requestCardImages();
      });
    }
  }

  function revokePreviews() {
    previewEpoch += 1;
    const player = byId('audioPreview');
    if (player.src) {
      player.pause();
      player.removeAttribute('src');
      player.load();
      player.hidden = true;
    }
    for (const preview of previews.values()) if (preview.url) URL.revokeObjectURL(preview.url);
    previews.clear();
    pendingPreviews.clear();
  }

  // The native command returns a bounded clip with a canonical 16-bit PCM header.
  async function cardBlob(repo, item) {
    const args = { id: repo.backendId, path: item.path };
    if (item.availability === 'local') {
      if (item.contentPreview === 'video') return videoCover(await invoke('preview_video', args), item.ext);
      if (item.contentPreview === 'audio') return waveform(await invoke('preview_wav', args));
      // Only keep small originals in the 96-entry card cache. Larger files
      // use the bounded JPEG path or remain available through the inspector.
      if (item.size <= 1024 * 1024 && ['gif', 'ico', 'avif'].includes(item.ext)) {
        return new Blob([await invoke('preview_file', args)], { type: item.previewType });
      }
    }
    return new Blob([await invoke('card_thumbnail', args)], { type: 'image/jpeg' });
  }

  function stopFilePreview() {
    if (inspectedPreview !== null) revokePreviews();
    inspectedPreview = null;
  }
  function renderInspector() {
    if (state.home) return;
    const found = findItemAcrossRepos(state.inspectedId);
    const item = found?.item;
    const kind = item?.availability === 'local' && item.contentPreview;
    const command = kind === 'text' ? 'preview_text' : kind === 'audio' ? 'preview_wav'
      : kind === 'video' ? 'preview_video' : kind === 'thumbnail' ? 'card_thumbnail'
      : item?.previewType ? 'preview_file' : null;
    const key = command ? item.id + '/' + item.contentHash + '/' + item.availability : null;
    if (key !== inspectedPreview) {
      revokePreviews();
      inspectedPreview = key;
    }
    if (command) {
      const preview = previews.get(item.id);
      item.previewImage = preview?.audio ? null : preview?.url;
      item.previewCode = preview?.text;
      item.previewAudio = preview?.audio;
      item.previewError = preview?.error;
      const player = byId('audioPreview');
      if (preview?.audio && player.src !== preview.url) {
        player.src = preview.url;
        player.hidden = false;
      }
    }
    drawInspector();
    if (!command || previews.has(item.id) || pendingPreviews.has(item.id)) return;
    const epoch = previewEpoch;
    pendingPreviews.set(item.id, epoch);
    void invoke(command, { id: found.repo.backendId, path: item.path }).then(async (bytes) => {
      if (epoch !== previewEpoch) return;
      if (kind === 'text') previews.set(item.id, { text: bytes });
      else if (kind === 'audio') previews.set(item.id, wavPreview(bytes));
      else if (kind === 'video') {
        const blob = await videoCover(bytes, item.ext);
        if (epoch === previewEpoch) previews.set(item.id, { url: URL.createObjectURL(blob) });
      }
      else previews.set(item.id, { url: URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: item.previewType })) });
    }).catch(() => {
      if (epoch === previewEpoch) previews.set(item.id, { error: kind === 'audio' ? '无法解码此音频，请检查文件及声道格式' :
        kind === 'video' ? '无法提取视频封面，请检查系统解码支持或文件大小' :
        kind === 'text' ? '无法读取文本，请检查文件或 UTF-8 编码' : '无法读取图片' });
    }).finally(() => {
      if (pendingPreviews.get(item.id) === epoch) pendingPreviews.delete(item.id);
      if (epoch === previewEpoch && state.inspectedId === item.id) renderInspector();
    });
  }

  function clearPreviews() {
    revokePreviews();
    for (const url of cardCache.values()) URL.revokeObjectURL(url);
    cardCache.clear();
  }

  return {observeCardThumbnails, renderInspector, stopFilePreview, clearPreviews, cardBlob};
}
