<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref } from "vue";
import Icon from "../components/Icon.vue";
import { t } from "../i18n/index.js";
import { createNoteController } from "./controller.js";

const invoke = window.__TAURI__.core.invoke;
const win = window.__TAURI__.window.getCurrentWindow();

const notes = ref([]);
const activeId = ref("");
const openedIds = ref([]);
const body = ref("");
const status = ref("saved");
const errorText = ref("");
const bodyEl = ref(null);
const collapsed = ref(false);
const closePrompt = ref(false);
/// 每个便签的内存草稿与未保存标记；切换标签/关闭标签不会丢草稿。
const drafts = reactive({});
const dirty = reactive({});
/// 输入法组词期间不要改任何会触发重渲染的状态：v-model 此时还没把
/// 组合中的文字写回 body，一次重渲染就会把 textarea 的值盖回去，
/// 组合被打断，表现为“保存时无法输入”。
const composing = ref(false);
let pendingStatus = null;
let pendingSaved = null;

let controller = null;
let unlistenClose = null;
let unlistenCollapsed = null;
let unlistenActive = null;
let leaveTimer = null;
let closing = false;
/// 展开后的短暂宽限期：从边线展开时光标可能还在窗口外，不能马上又收起。
let expandGraceUntil = 0;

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
  if (status.value === "unsaved") return t("notes.unsaved");
  if (status.value === "error") return t("notes.saveFailed");
  return t("notes.saved");
});

function addOpen(id) {
  if (id && !openedIds.value.includes(id)) openedIds.value.push(id);
}

/// 标签标题只读后端保存后的 title，避免输入/输入法组词时反复重渲染标签条。
function tabLabel(note) {
  const text = String(note && note.title ? note.title : "").trim();
  return text || t("main.notesBlank");
}

/// 标签上最多显示 4 个字符，其余用省略号；完整标题放在 tooltip。
function tabLabelShort(note) {
  const chars = Array.from(tabLabel(note));
  return chars.length > 4 ? `${chars.slice(0, 4).join("")}…` : chars.join("");
}

function values() {
  // 取 textarea 的实时值，避免 v-model 尚未回写时漏掉最后一个字符。
  return { title: "", body: bodyEl.value ? bodyEl.value.value : body.value };
}

function onInput(e) {
  if (composing.value) return;
  const id = activeId.value;
  if (!id) return;
  drafts[id] = e && e.target ? e.target.value : body.value;
  dirty[id] = true;
  status.value = "unsaved";
  if (errorText.value) errorText.value = "";
}

function applyStatus(next, err) {
  status.value = next;
  if (err) errorText.value = String(err && err.message ? err.message : err);
}

function onStatus(next, err) {
  if (composing.value) {
    pendingStatus = [next, err];
    return;
  }
  applyStatus(next, err);
}

/// 保存完成后只更新当前标签的标题/时间，不再重新拉整份列表。
function applySaved(id, res) {
  const meta = notes.value.find((n) => n.id === id);
  if (!meta) return;
  if (res && typeof res.title === "string") meta.title = res.title;
  if (res && res.updated_ms) meta.updated_ms = Number(res.updated_ms) || meta.updated_ms;
}

function onSaved(id, res) {
  if (composing.value) {
    pendingSaved = [id, res];
    return;
  }
  applySaved(id, res);
}

function onCompositionStart() {
  composing.value = true;
}

function onCompositionEnd() {
  composing.value = false;
  nextTick(() => {
    if (composing.value) return;
    if (pendingStatus) {
      const [next, err] = pendingStatus;
      pendingStatus = null;
      applyStatus(next, err);
    }
    if (pendingSaved) {
      const [id, res] = pendingSaved;
      pendingSaved = null;
      applySaved(id, res);
    }
    const id = activeId.value;
    if (id) {
      drafts[id] = bodyEl.value ? bodyEl.value.value : body.value;
      dirty[id] = true;
      status.value = "unsaved";
    }
  });
}

async function loadTabs() {
  const list = (await invoke("note_list", { query: null })) || [];
  notes.value = list.slice().sort((a, b) => a.created_ms - b.created_ms);
  // 工具箱里删掉的便签不再占着标签。
  openedIds.value = openedIds.value.filter((id) =>
    notes.value.some((n) => n.id === id),
  );
  // 便签已在工具箱删除时，对应的内存草稿也一起丢掉。
  for (const id of Object.keys(drafts)) {
    if (!notes.value.some((n) => n.id === id)) {
      delete drafts[id];
      delete dirty[id];
    }
  }
}

async function loadActive(id) {
  if (!id) {
    activeId.value = "";
    body.value = "";
    status.value = "saved";
    return;
  }
  const note = await invoke("note_get", { id });
  activeId.value = id;
  body.value = drafts[id] !== undefined ? drafts[id] : note.body || "";
  status.value = dirty[id] ? "unsaved" : "saved";
  errorText.value = "";
}

async function selectTab(id) {
  if (!id || id === activeId.value) return;
  // 未保存内容留在 drafts 里，切回来还在；这里不做任何保存。
  await invoke("note_set_active", { id });
  await loadActive(id);
  await loadTabs();
}

/// 关闭单个标签：只从标签栏移除，不删除便签本身；草稿保留在内存。
async function closeTab(id) {
  if (!id) return;
  if (id !== activeId.value) {
    openedIds.value = openedIds.value.filter((x) => x !== id);
    return;
  }
  const idx = openedIds.value.indexOf(id);
  const next = openedIds.value[idx + 1] || openedIds.value[idx - 1];
  openedIds.value = openedIds.value.filter((x) => x !== id);
  if (!next) {
    // 最后一个标签：关闭整个便签窗口（有未保存内容会弹确认）。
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
    const meta = await invoke("note_new");
    addOpen(meta.id);
    await loadTabs();
    await loadActive(meta.id);
    await nextTick();
    bodyEl.value?.focus();
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
  }
}

function dirtyIds() {
  return Object.keys(dirty).filter((id) => dirty[id]);
}

async function doClose() {
  if (closing) return;
  closing = true;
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

function requestClose() {
  if (closing) return;
  if (dirtyIds().length) {
    // 收起态整窗在屏幕外，先展开再弹保存确认。
    if (collapsed.value) {
      invoke("note_expand")
        .then((ok) => {
          if (ok) collapsed.value = false;
        })
        .catch(() => {});
    }
    closePrompt.value = true;
    return;
  }
  void doClose();
}

async function saveNoteById(id) {
  const text =
    id === activeId.value
      ? bodyEl.value
        ? bodyEl.value.value
        : body.value
      : drafts[id] ?? "";
  try {
    const res = await invoke("note_save", { id, title: "", body: text });
    applySaved(id, res);
    delete drafts[id];
    delete dirty[id];
    if (id === activeId.value) {
      body.value = text;
      status.value = "saved";
    }
    return true;
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
    return false;
  }
}

async function saveActive() {
  if (composing.value) return false;
  const id = activeId.value;
  if (!id) return true;
  const ok = await controller.saveNow();
  if (ok) {
    delete drafts[id];
    delete dirty[id];
  }
  return ok;
}

async function saveAllAndClose() {
  for (const id of dirtyIds()) {
    if (!(await saveNoteById(id))) return;
  }
  closePrompt.value = false;
  await doClose();
}

function discardAndClose() {
  // 明确放弃修改：清掉所有草稿，避免下次打开同一便签时又冒出来。
  for (const id of Object.keys(dirty)) {
    delete dirty[id];
    delete drafts[id];
  }
  closePrompt.value = false;
  void doClose();
}

function cancelClose() {
  closePrompt.value = false;
}

function onKeyDown(e) {
  if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === "s") {
    e.preventDefault();
    if (!closePrompt.value) void saveActive();
  }
}

function startResize(dir) {
  win.startResizeDragging(dir).catch(() => {});
}

/// 拖动区默认把双击解释成最大化；便签最大化会跑到屏幕左上角。
function onBarMouseDown(e) {
  if (e.detail > 1) {
    e.preventDefault();
    e.stopPropagation();
  }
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
  if (Date.now() < expandGraceUntil) return;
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
  if (!collapsed.value) {
    if (leaveTimer) {
      clearTimeout(leaveTimer);
      leaveTimer = null;
    }
    expandGraceUntil = Date.now() + 500;
  }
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
  await loadActive(id);
  await loadTabs();
}

/// 窗口重新获得焦点时刷新标签列表，补上工具箱里删除的非活动便签。
function onWindowFocus() {
  revive();
  void loadTabs();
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
    onSaved,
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
  } catch {
    // 事件通道不可用时仍可编辑当前标签
  }

  window.addEventListener("focus", onWindowFocus);
  window.addEventListener("keydown", onKeyDown);

  await nextTick();
  await invoke("window_ready").catch(() => {});
  bodyEl.value?.focus();
});

onBeforeUnmount(() => {
  window.removeEventListener("focus", onWindowFocus);
  window.removeEventListener("keydown", onKeyDown);
  if (typeof unlistenClose === "function") unlistenClose();
  if (typeof unlistenCollapsed === "function") unlistenCollapsed();
  if (typeof unlistenActive === "function") unlistenActive();
  if (leaveTimer) clearTimeout(leaveTimer);
});
</script>

<template>
  <div
    class="note-win"
    :class="{ collapsed }"
    @mouseenter="onHover"
    @mousemove="onHover"
    @mouseleave="onLeave"
  >
    <div v-if="collapsed" class="note-collapsed"></div>

    <template v-else>
      <header class="note-bar" data-tauri-drag-region @mousedown="onBarMouseDown">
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
            <span class="note-tab-text">{{ tabLabelShort(n) }}</span>
            <span v-if="dirty[n.id]" class="note-tab-dot" :title="$t('notes.unsaved')" />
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

      <textarea
        ref="bodyEl"
        v-model="body"
        class="note-body"
        :placeholder="$t('notes.bodyPlaceholder')"
        spellcheck="false"
        @input="onInput"
        @compositionstart="onCompositionStart"
        @compositionend="onCompositionEnd"
      ></textarea>

      <footer class="note-foot">
        <span
          class="note-status"
          :class="status"
          :title="errorText || $t('notes.saveHint')"
        >{{ statusText }}</span>
      </footer>

      <div
        v-for="[cls, dir] in resizeDirs"
        :key="cls"
        class="rz"
        :class="cls"
        @pointerdown.prevent="startResize(dir)"
      ></div>
    </template>

    <div v-if="closePrompt" class="note-modal-mask" @click.self="cancelClose">
      <div class="note-modal">
        <p class="note-modal-text">{{ $t("notes.unsavedPrompt") }}</p>
        <div class="note-modal-acts">
          <button type="button" class="note-modal-btn" @click="cancelClose">
            {{ $t("common.cancel") }}
          </button>
          <button type="button" class="note-modal-btn danger" @click="discardAndClose">
            {{ $t("notes.discardClose") }}
          </button>
          <button type="button" class="note-modal-btn primary" @click="saveAllAndClose">
            {{ $t("notes.saveClose") }}
          </button>
        </div>
      </div>
    </div>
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
  background: var(--bg-panel);
}

.note-win.collapsed {
  padding: 0;
  background: var(--accent);
}

/* 收起时整窗平移到屏幕外，只在屏幕边缘留一条 8px 的边线。 */
.note-collapsed {
  width: 100%;
  height: 100%;
  background: var(--accent);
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
  align-items: flex-end;
  gap: 2px;
  min-height: 34px;
  margin: 0 calc(-1 * var(--sp-3));
  padding: 6px var(--sp-2) 0;
  overflow-x: auto;
  overflow-y: hidden;
  border-bottom: 1px solid var(--border-subtle);
  background: var(--bg-panel);
}

/* 卡片式标签：活动标签与下方内容同底色，底边盖住分隔线形成连通。 */
.note-tab-item {
  display: inline-flex;
  align-items: center;
  flex: 0 0 auto;
  border: 1px solid var(--border-subtle);
  border-bottom: 0;
  border-radius: 8px 8px 0 0;
  background: var(--bg-hover);
  margin-bottom: -1px;
  overflow: hidden;
}

.note-tab-item:hover { background: var(--bg-hover); }
.note-tab-item.active {
  background: var(--bg-panel);
  border-bottom: 1px solid var(--bg-panel);
}

.note-tab-main {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  flex: 1 1 auto;
  min-width: 0;
  padding: 7px 4px 6px 10px;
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
  margin-bottom: 4px;
  border: 0;
  border-radius: var(--r-sm);
  background: none;
  color: var(--text-muted);
  cursor: pointer;
}
.note-tab-add:hover { background: var(--bg-hover); color: var(--text-primary); }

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
  box-shadow: none;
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
.note-status.unsaved { color: var(--accent); }

.note-tab-dot {
  width: 6px;
  height: 6px;
  flex: none;
  border-radius: 50%;
  background: var(--accent);
}

.note-modal-mask {
  position: fixed;
  inset: 0;
  z-index: 20;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: var(--sp-4);
  background: rgba(0, 0, 0, 0.28);
}

.note-modal {
  width: 100%;
  max-width: 300px;
  padding: var(--sp-4);
  border: 1px solid var(--border-default);
  border-radius: var(--r-md);
  background: var(--bg-panel);
  box-shadow: 0 12px 32px rgba(0, 0, 0, 0.28);
}

.note-modal-text {
  margin: 0 0 var(--sp-4);
  color: var(--text-primary);
  font-size: var(--fs-sm);
  line-height: 1.5;
}

.note-modal-acts {
  display: flex;
  justify-content: flex-end;
  flex-wrap: wrap;
  gap: var(--sp-2);
}

.note-modal-btn {
  height: 28px;
  padding: 0 10px;
  border: 1px solid var(--border-default);
  border-radius: var(--r-sm);
  background: var(--bg-hover);
  color: var(--text-primary);
  font: inherit;
  font-size: var(--fs-xs);
  cursor: pointer;
}

.note-modal-btn:hover { background: var(--bg-active, var(--bg-hover)); }
.note-modal-btn.primary {
  border-color: var(--accent);
  background: var(--accent);
  color: var(--accent-text);
}
.note-modal-btn.danger { color: var(--danger, #d9534f); }
</style>
