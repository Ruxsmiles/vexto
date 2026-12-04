// 便签窗口的保存队列与几何上报。
//
// 保存必须串行：上一次 `note_save` 返回后才发下一次，否则网络/IPC 乱序会让
// 旧内容覆盖新内容。`updated_ms` 只由后端生成，这里只保存返回值。
export function createNoteController({ invoke, getId, getValues, onStatus }) {
  let timer = null;
  let pending = false;
  let changed = false;
  let running = null;
  let lastUpdated = 0;

  async function saveOnce() {
    const id = getId();
    if (!id) return true;
    const { title, body } = getValues();
    onStatus("saving");
    try {
      const res = await invoke("note_save", { id, title, body });
      lastUpdated = Number(res && res.updated_ms) || 0;
      onStatus("saved");
      return true;
    } catch (e) {
      onStatus("error", e);
      return false;
    }
  }

  function pump() {
    if (running) return running;
    if (!pending) return Promise.resolve(true);
    pending = false;
    running = (async () => {
      const ok = await saveOnce();
      running = null;
      if (!ok) {
        // 保留待保存状态，下次失焦 / 关闭 / 输入还能重试。
        pending = true;
        return false;
      }
      if (pending) return pump();
      return true;
    })();
    return running;
  }

  /// 输入变化：400 ms 防抖；防抖到点时把批次交给串行队列。
  function markDirty() {
    changed = true;
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => {
      timer = null;
      if (changed) {
        changed = false;
        pending = true;
      }
      void pump();
    }, 400);
  }

  /// 失焦 / 隐藏 / 关闭前立即保存。`force` 用于关闭：即使内容没变也落一次盘。
  async function flush({ force = false } = {}) {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
    if (force || changed) {
      pending = true;
      changed = false;
    }
    let ok = true;
    while (running) ok = await running;
    if (pending) ok = await pump();
    while (running) ok = await running;
    return ok;
  }

  return { markDirty, flush, lastUpdated: () => lastUpdated };
}

/// 窗口移动 / 缩放后 300 ms 上报一次逻辑坐标。
/// 前端算的是 CSS 逻辑像素；后端按当前 scaleFactor 再做一次夹取。
export function startGeometryReporter({ invoke, getId, win }) {
  let timer = null;
  const offs = [];

  async function report() {
    try {
      const id = getId();
      if (!id) return;
      const scale = (await win.scaleFactor()) || 1;
      const pos = await win.outerPosition();
      const size = await win.innerSize();
      const x = Math.round(pos.x / scale);
      const y = Math.round(pos.y / scale);
      const w = Math.round(size.width / scale);
      const h = Math.round(size.height / scale);
      await invoke("note_set_geometry", { id, x, y, w, h });
    } catch {
      // 窗口正在销毁时读几何会失败，忽略即可。
    }
  }

  function schedule() {
    if (timer) clearTimeout(timer);
    timer = setTimeout(report, 300);
  }

  const track = (pending) => {
    Promise.resolve(pending)
      .then((off) => {
        if (typeof off === "function") offs.push(off);
      })
      .catch(() => {});
  };
  track(win.onMoved(schedule));
  track(win.onResized(schedule));

  return () => {
    if (timer) clearTimeout(timer);
    for (const off of offs) {
      try {
        off();
      } catch {
        // 窗口已销毁时 unlisten 可能抛错
      }
    }
  };
}
