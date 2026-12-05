<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import Icon from "../components/Icon.vue";
import { t } from "../i18n/index.js";
import { createNoteController } from "./controller.js";

const invoke = window.__TAURI__.core.invoke;
const win = window.__TAURI__.window.getCurrentWindow();

const notes = ref([]);
const activeId = ref("");
const openedIds = ref([]);
const title = ref("");
const body = ref("");
const status = ref("saved");
const errorText = ref("");
const titleEl = ref(null);
const collapsed = ref(false);

let controller = null;
let unlistenClose = null;
let unlistenCollapsed = null;
let unlistenActive = null;
let unlistenChanged = null;
let leaveTimer = null;
let closing = false;

const resizeDirs = [
  ["rz-n", "North"],
  ["rz-s", "South"],
  ["rz-e", "East"],
  ["rz-w", "West"],
  ["rz-ne", "NorthEast"],
  ["rz-nw", "NorthWest"],
  ["rz-se", "SouthEast"],
  ["rz-sw", "SouthWest"],
];

const openTabs = computed(() =>
  openedIds.value
    .map((id) => notes.value.find((n) => n.id === id))
    .filter(Boolean),
);
const statusText = computed(() => {
  if (status.value === "saving") return t("notes.saving");
  if (status.value === "error") return t("notes.saveFailed");
  return t("notes.saved");
});

function addOpen(id) {
  if (id && !openedIds.value.includes(id)) openedIds.value.push(id);
}

function tabLabel(note) {
  const text = String(note && note.title ? note.title : "").trim();
  return text || t("main.notesBlank");
}

function values() {
  return { title: title.value, body: body.value };
}

function onInput() {
  if (status.value === "error") errorText.value = "";
  controller?.markDirty();
}

function onStatus(next, err) {
  status.value = next;
  if (err) errorText.value = String(err && err.message ? err.message : err);
}

async function loadTabs() {
  const list = (await invoke("note_list", { query: null })) || [];
  notes.value = list.slice().sort((a, b) => a.created_ms - b.created_ms);
  // 工具箱里删掉的便签不再占着标签。
  openedIds.value = openedIds.value.filter((id) =>
    notes.value.some((n) => n.id === id),
  );
}

async function loadActive(id) {
  if (!id) {
    activeId.value = "";
    title.value = "";
    body.value = "";
    return;
  }
  const note = await invoke("note_get", { id });
  activeId.value = id;
  title.value = note.title || "";
  body.value = note.body || "";
}

async function selectTab(id) {
  if (!id || id === activeId.value) return;
  await controller?.flush();
  await invoke("note_set_active", { id });
  await loadActive(id);
  await loadTabs();
}

/// 关闭单个标签：只从标签栏移除，不删除便签本身。
async function closeTab(id) {
  if (!id) return;
  if (id !== activeId.value) {
    openedIds.value = openedIds.value.filter((x) => x !== id);
    return;
  }
  await controller?.flush();
  const idx = openedIds.value.indexOf(id);
  const next = openedIds.value[idx + 1] || openedIds.value[idx - 1];
  openedIds.value = openedIds.value.filter((x) => x !== id);
  if (!next) {
    // 最后一个标签：关闭整个便签窗口。
    await requestClose();
    return;
  }
  try {
    await invoke("note_set_active", { id: next });
    await loadActive(next);
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
  }
}

async function newNote() {
  try {
    await controller?.flush();
    const meta = await invoke("note_new");
    addOpen(meta.id);
    await loadTabs();
    await loadActive(meta.id);
    await nextTick();
    titleEl.value?.focus();
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
  }
}

async function requestClose() {
  if (closing) return;
  closing = true;
  const ok = controller ? await controller.flush({ force: true }) : true;
  if (!ok && !window.confirm(t("notes.saveFailedConfirm"))) {
    closing = false;
    return;
  }
  try {
    await invoke("note_close");
    if (await win.isVisible().catch(() => false)) {
      await win.destroy().catch(() => {});
    }
  } catch (e) {
    closing = false;
    errorText.value = String(e && e.message ? e.message : e);
    try {
      await win.destroy();
    } catch {
      // 窗口已经关闭或没有 destroy 权限
    }
  }
}

function startResize(dir) {
  win.startResizeDragging(dir).catch(() => {});
}

function flushOnBlur() {
  void controller?.flush();
}

function flushOnHidden() {
  if (document.visibilityState === "hidden") void controller?.flush();
}

async function onHover() {
  if (leaveTimer) {
    clearTimeout(leaveTimer);
    leaveTimer = null;
  }
  if (!collapsed.value) return;
  try {
    // 后端在收起动画中会排队这次展开；只有它确认已展开才切布局。
    const expanded = await invoke("note_expand");
    if (expanded) collapsed.value = false;
  } catch {
    // 后端未允许展开时保持标签态
  }
}

function onLeave() {
  if (collapsed.value || document.hasFocus()) return;
  if (leaveTimer) clearTimeout(leaveTimer);
  leaveTimer = setTimeout(() => {
    leaveTimer = null;
    if (!collapsed.value && !document.hasFocus()) {
      invoke("note_collapse").catch(() => {});
    }
  }, 180);
}

function onCollapsedEvent(ev) {
  collapsed.value = !!ev?.payload;
}

/// 窗口被 hide 后再从工具箱打开时页面不会重新加载：必须在这里把关闭锁解开，
/// 否则 `closing` 永远停在 true，关闭按钮和 Alt+F4 都会静默失效。
function revive() {
  closing = false;
  errorText.value = "";
}

async function onActiveEvent(ev) {
  revive();
  const id = ev && typeof ev.payload === "string" ? ev.payload : "";
  if (!id) return;
  addOpen(id);
  if (id === activeId.value) {
    await loadTabs();
    return;
  }
  await controller?.flush();
  await loadActive(id);
  await loadTabs();
}

async function onChanged() {
  try {
    await loadTabs();
    if (!activeId.value && notes.value.length) {
      await loadActive(notes.value[0].id);
    }
  } catch {
    // 保存事件刷新失败不阻塞编辑
  }
}

onMounted(async () => {
  try {
    const state = await invoke("note_window_state");
    await loadTabs();
    let id = state && state.active ? state.active : "";
    if (!id && notes.value.length) id = notes.value[0].id;
    addOpen(id);
    await loadActive(id);
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
  }

  controller = createNoteController({
    invoke,
    getId: () => activeId.value,
    getValues: values,
    onStatus,
  });

  try {
    unlistenClose = await win.onCloseRequested(async (event) => {
      event.preventDefault();
      await requestClose();
    });
  } catch {
    // 事件通道不可用时仍可用关闭按钮
  }
  try {
    unlistenCollapsed = await window.__TAURI__.event.listen(
      "note:collapsed",
      onCollapsedEvent,
    );
    unlistenActive = await window.__TAURI__.event.listen(
      "notes:active",
      onActiveEvent,
    );
    unlistenChanged = await window.__TAURI__.event.listen(
      "notes:changed",
      onChanged,
    );
  } catch {
    // 事件通道不可用时仍可编辑当前标签
  }

  window.addEventListener("blur", flushOnBlur);
  window.addEventListener("focus", revive);
  document.addEventListener("visibilitychange", flushOnHidden);

  await nextTick();
  await invoke("window_ready").catch(() => {});
  titleEl.value?.focus();
});

onBeforeUnmount(() => {
  window.removeEventListener("blur", flushOnBlur);
  window.removeEventListener("focus", revive);
  document.removeEventListener("visibilitychange", flushOnHidden);
  if (typeof unlistenClose === "function") unlistenClose();
  if (typeof unlistenCollapsed === "function") unlistenCollapsed();
  if (typeof unlistenActive === "function") unlistenActive();
  if (typeof unlistenChanged === "function") unlistenChanged();
  if (leaveTimer) clearTimeout(leaveTimer);
});
</script>

<template>
  <div
    class="note-win"
    :class="{ collapsed }"
    @mouseenter="onHover"
    @mouseleave="onLeave"
  >
    <div v-if="collapsed" class="note-tab" :title="$t('main.navNotes')">
      <button
        type="button"
        class="note-tab-close"
        :title="$t('notes.close')"
        :aria-label="$t('notes.close')"
        @click.stop="requestClose"
      >
        <Icon name="close" :size="12" />
      </button>
      <Icon name="note" :size="18" />
      <span class="note-tab-label">{{ $t("main.navNotes") }}</span>
    </div>

    <template v-else>
      <header class="note-bar" data-tauri-drag-region>
        <span class="note-mark" data-tauri-drag-region>
          <Icon name="note" :size="14" />
        </span>
        <span class="note-drag-fill" data-tauri-drag-region></span>
        <div class="note-actions" @mousedown.stop>
          <button
            type="button"
            class="note-btn close"
            :title="$t('notes.close')"
            :aria-label="$t('notes.close')"
            @click.stop="requestClose"
          >
            <Icon name="close" :size="14" />
          </button>
        </div>
      </header>

      <div class="note-tabs">
        <div
          v-for="n in openTabs"
          :key="n.id"
          class="note-tab-item"
          :class="{ active: n.id === activeId }"
        >
          <button
            type="button"
            class="note-tab-main"
            :title="tabLabel(n)"
            @click="selectTab(n.id)"
          >
            <span class="note-tab-text">{{ tabLabel(n) }}</span>
          </button>
          <button
            type="button"
            class="note-tab-x"
            :title="$t('notes.closeTab')"
            :aria-label="$t('notes.closeTab')"
            @click.stop="closeTab(n.id)"
          >
            <Icon name="close" :size="10" />
          </button>
        </div>
        <button
          class="note-tab-add"
          type="button"
          :title="$t('notes.new')"
          :aria-label="$t('notes.new')"
          @click="newNote"
        >
          <Icon name="plus" :size="12" />
        </button>
      </div>

      <div class="note-title-row">
        <input
          ref="titleEl"
          v-model="title"
          class="note-title"
          type="text"
          maxlength="200"
          :placeholder="$t('notes.titlePlaceholder')"
          @input="onInput"
        />
      </div>

      <textarea
        v-model="body"
        class="note-body"
        :placeholder="$t('notes.bodyPlaceholder')"
        spellcheck="false"
        @input="onInput"
      ></textarea>

      <footer class="note-foot">
        <span class="note-status" :class="status" :title="errorText">{{ statusText }}</span>
      </footer>

      <div
        v-for="[cls, dir] in resizeDirs"
        :key="cls"
        class="rz"
        :class="cls"
        @pointerdown.prevent="startResize(dir)"
      ></div>
    </template>
  </div>
</template>

<style scoped>
.note-win {
  position: relative;
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  padding: 0 var(--sp-3) var(--sp-2);
  box-sizing: border-box;
}

.note-win.collapsed {
  padding: 0;
}

.note-tab {
  position: relative;
  flex: 1 1 auto;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 6px;
  color: var(--text-muted);
  cursor: default;
}

.note-tab-close {
  position: absolute;
  top: 2px;
  right: 2px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 18px;
  height: 18px;
  padding: 0;
  border: 0;
  border-radius: var(--r-sm);
  background: none;
  color: var(--text-muted);
  cursor: pointer;
}
.note-tab-close:hover { background: var(--danger, #d9534f); color: #fff; }

.note-tab-label {
  writing-mode: vertical-rl;
  font-size: var(--fs-xs);
  letter-spacing: 0.12em;
  color: var(--text-dim);
}

.note-bar {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: var(--sp-2);
  height: var(--h-titlebar);
  margin: 0 calc(-1 * var(--sp-3));
  padding: 0 var(--sp-2) 0 var(--sp-3);
  border-bottom: 1px solid var(--border-subtle);
}

.note-mark {
  display: inline-flex;
  flex: none;
  color: var(--accent);
}

.note-drag-fill {
  flex: 1 1 auto;
  min-width: 0;
  height: 100%;
}

.note-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex: none;
}

.note-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  border: 0;
  border-radius: var(--r-sm);
  background: none;
  color: var(--text-muted);
  cursor: pointer;
  transition: background var(--dur-fast) var(--ease-out),
    color var(--dur-fast) var(--ease-out);
}

.note-btn:hover {
  background: var(--bg-hover);
  color: var(--text-primary);
}

.note-btn.on {
  color: var(--accent);
  background: var(--accent-soft);
}

.note-btn.close:hover {
  background: var(--danger, #d9534f);
  color: #fff;
}

.note-tabs {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  gap: 2px;
  min-height: 30px;
  margin: 0 calc(-1 * var(--sp-3));
  padding: 2px var(--sp-2);
  overflow-x: auto;
  border-bottom: 1px solid var(--border-subtle);
}

.note-tab-item {
  display: inline-flex;
  align-items: center;
  flex: 0 0 auto;
  max-width: 170px;
  border-radius: var(--r-sm);
  background: transparent;
}

.note-tab-item:hover { background: var(--bg-hover); }
.note-tab-item.active { background: var(--accent-soft); }

.note-tab-main {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  flex: 1 1 auto;
  min-width: 0;
  padding: 4px 2px 4px 8px;
  border: 0;
  background: none;
  color: var(--text-muted);
  font: inherit;
  font-size: var(--fs-xs);
  cursor: pointer;
}

.note-tab-item.active .note-tab-main { color: var(--text-primary); }

.note-tab-x {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: none;
  width: 18px;
  height: 18px;
  margin-right: 4px;
  padding: 0;
  border: 0;
  border-radius: var(--r-sm);
  background: none;
  color: var(--text-muted);
  cursor: pointer;
  opacity: 0;
  pointer-events: none;
  transition: opacity var(--dur-fast) var(--ease-out);
}

/* 当前标签常显关闭按钮；其它标签悬停才出现。 */
.note-tab-item:hover .note-tab-x,
.note-tab-item.active .note-tab-x {
  opacity: 1;
  pointer-events: auto;
}

.note-tab-x:hover { background: var(--danger, #d9534f); color: #fff; }

.note-tab-text {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.note-tab-add {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
  width: 24px;
  height: 24px;
  border: 0;
  border-radius: var(--r-sm);
  background: none;
  color: var(--text-muted);
  cursor: pointer;
}
.note-tab-add:hover { background: var(--bg-hover); color: var(--text-primary); }

.note-title-row {
  flex: 0 0 auto;
  padding: var(--sp-2) var(--sp-1) 0;
}

.note-title {
  width: 100%;
  box-sizing: border-box;
  height: 28px;
  padding: 0 var(--sp-2);
  border: 0;
  border-radius: var(--r-sm);
  background: none;
  color: var(--text-primary);
  font-family: inherit;
  font-size: var(--fs-md);
  font-weight: 600;
  outline: none;
}

.note-title::placeholder { color: var(--text-disabled); font-weight: 400; }
.note-title:focus { background: var(--bg-hover); }

.note-body {
  flex: 1 1 auto;
  min-height: 0;
  width: 100%;
  padding: var(--sp-2);
  border: 0;
  background: none;
  color: var(--text-primary);
  font-family: inherit;
  font-size: var(--fs-md);
  line-height: var(--lh-normal);
  resize: none;
  outline: none;
  box-sizing: border-box;
}

.note-body::placeholder { color: var(--text-disabled); }

.note-foot {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: flex-end;
  height: 20px;
  padding: 0 var(--sp-2);
}

.note-status {
  color: var(--text-dim);
  font-size: var(--fs-xs);
  font-variant-numeric: tabular-nums;
}

.note-status.error { color: var(--danger, #d9534f); }
</style>
