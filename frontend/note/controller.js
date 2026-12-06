// 便签窗口的手动保存。
//
// 自动保存会在输入/组词过程中触发 IPC 与重渲染，曾导致输入被覆盖、卡顿；
// 现在只在用户按 Ctrl+S 或关闭确认时保存。
export function createNoteController({ invoke, getId, getValues, onStatus, onSaved }) {
  let running = null;

  async function saveNow() {
    if (running) return running;
    const id = getId();
    if (!id) return true;
    const { title, body } = getValues();
    onStatus("saving");
    running = (async () => {
      try {
        const res = await invoke("note_save", { id, title, body });
        onStatus("saved");
        onSaved?.(id, res);
        return true;
      } catch (e) {
        onStatus("error", e);
        return false;
      } finally {
        running = null;
      }
    })();
    return running;
  }

  return { saveNow };
}
