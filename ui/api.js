// EdgeKVM 控制界面接口访问模块：一次性口令引导、同源 fetch 与 SSE 实时订阅。

const TOKEN_STORAGE_KEY = 'edgekvm_control_token';

let memoryToken = '';

/** 从 window.location.hash 读取 #token=<hex>，写入内存与 sessionStorage 并立即从地址栏抹除。 */
export function bootstrapToken() {
  const hash = typeof window !== 'undefined' ? String(window.location.hash || '') : '';
  let fragmentToken = '';
  const marker = '#token=';
  if (hash.startsWith(marker)) {
    fragmentToken = hash.slice(marker.length).split('&')[0];
  } else if (hash.includes('token=')) {
    const part = hash.split('token=')[1];
    fragmentToken = part ? part.split('&')[0] : '';
  }
  if (fragmentToken) {
    let decoded = fragmentToken;
    try {
      decoded = decodeURIComponent(fragmentToken);
    } catch (_err) {
      decoded = fragmentToken;
    }
    memoryToken = decoded.trim();
    try {
      window.sessionStorage.setItem(TOKEN_STORAGE_KEY, memoryToken);
    } catch (_err) {
      // 无痕模式下 sessionStorage 可能不可用，仅保留内存口令。
    }
    try {
      // 立即抹掉地址栏里的 #token=，避免口令残留在浏览器历史中。
      const cleanUrl = `${window.location.pathname}${window.location.search}`;
      window.history.replaceState(null, '', cleanUrl);
    } catch (_err) {
      // 某些受限环境禁止 replaceState，忽略即可。
    }
    return memoryToken;
  }
  try {
    memoryToken = window.sessionStorage.getItem(TOKEN_STORAGE_KEY) || '';
  } catch (_err) {
    memoryToken = '';
  }
  return memoryToken;
}

export function currentToken() {
  return memoryToken;
}

export function storeToken(token) {
  memoryToken = String(token || '').trim();
  try {
    window.sessionStorage.setItem(TOKEN_STORAGE_KEY, memoryToken);
  } catch (_err) {
    // 忽略存储不可用；内存口令仍然生效。
  }
}

export function clearStoredToken() {
  memoryToken = '';
  try {
    window.sessionStorage.removeItem(TOKEN_STORAGE_KEY);
  } catch (_err) {
    // 忽略存储不可用。
  }
}

/** 把快照里的 DeviceId（32 字节数组或带分隔符十六进制串）统一规整为 64 位小写十六进制。 */
export function deviceIdHex(value) {
  if (Array.isArray(value)) {
    return value.map((byte) => (Number(byte) & 0xff).toString(16).padStart(2, '0')).join('');
  }
  if (typeof value === 'string') {
    return value.replace(/[^0-9a-fA-F]/g, '').toLowerCase();
  }
  return '';
}

export function shortDeviceId(value) {
  const clean = deviceIdHex(value);
  return clean.length > 12 ? `${clean.slice(0, 12)}…` : clean || '--';
}

export class ControlApi {
  constructor(token) {
    this.token = token;
  }

  setToken(token) {
    this.token = token;
  }

  authHeaders() {
    return { Authorization: `Bearer ${this.token}` };
  }

  async request(path, method = 'GET', body) {
    const headers = this.authHeaders();
    const init = { method, headers, cache: 'no-store' };
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    let response;
    try {
      response = await fetch(path, init);
    } catch (_err) {
      const networkErr = new Error('无法连接本机后台引擎，请确认后台引擎仍在运行。');
      networkErr.code = 'network_error';
      throw networkErr;
    }
    const text = await response.text();
    let payload = null;
    if (text) {
      try {
        payload = JSON.parse(text);
      } catch (_err) {
        payload = null;
      }
    }
    if (!response.ok) {
      const message = payload && payload.message ? payload.message : `请求失败（${response.status}）`;
      const err = new Error(message);
      err.code = payload && payload.error ? payload.error : `http_${response.status}`;
      err.status = response.status;
      throw err;
    }
    return payload;
  }

  getState() {
    return this.request('/api/state');
  }

  scanNearby() {
    return this.request('/api/discovery/scan', 'POST', {});
  }

  startPairing(target) {
    return this.request('/api/pairing/start', 'POST', { target });
  }

  respondPairing(sessionId, accept) {
    return this.request('/api/pairing/respond', 'POST', { session_id: sessionId, accept });
  }

  approvePeer(deviceId, accept) {
    return this.request('/api/peers/approve', 'POST', { device_id: deviceId, accept });
  }

  removePeer(deviceId) {
    return this.request('/api/peers/remove', 'POST', { device_id: deviceId });
  }

  leaveGroup() {
    return this.request('/api/group/leave', 'POST', {});
  }

  dragDevice(deviceId, x, y) {
    return this.request('/api/layout/drag', 'POST', { device_id: deviceId, x, y });
  }

  updateSwitches(patch) {
    return this.request('/api/switches', 'POST', patch);
  }

  updateRouting(patch) {
    return this.request('/api/routing', 'POST', patch);
  }

  switchFocus(deviceId) {
    return this.request('/api/focus/switch', 'POST', { device_id: deviceId });
  }

  eventsUrl() {
    return `/api/events?token=${encodeURIComponent(this.token)}`;
  }

  openEvents(handlers) {
    const source = new EventSource(this.eventsUrl());
    source.addEventListener('snapshot', (event) => {
      try {
        handlers.onSnapshot(JSON.parse(event.data));
      } catch (err) {
        if (handlers.onParseError) handlers.onParseError(err);
      }
    });
    source.addEventListener('daemon_event', (event) => {
      try {
        handlers.onDaemonEvent(JSON.parse(event.data));
      } catch (err) {
        if (handlers.onParseError) handlers.onParseError(err);
      }
    });
    source.onopen = () => {
      if (handlers.onOpen) handlers.onOpen();
    };
    source.onerror = () => {
      if (handlers.onError) handlers.onError(source);
    };
    return source;
  }
}
