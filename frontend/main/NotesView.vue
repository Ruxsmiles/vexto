<script setup>
import { onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import Icon from "../components/Icon.vue";
import NavToggle from "../components/NavToggle.vue";
import { useToast } from "../composables/useToast.js";
import { t } from "../i18n/index.js";

const toast = useToast();
const invoke = window.__TAURI__.core.invoke;
const props = defineProps({ active: { type: Boolean, default: false } });

const rows = ref([]);
const keyword = ref("");
const warning = ref("");
const total = ref(0);
const clearArmed = ref(false);
const armed = reactive({});
const armTimers = new Map();
const unlisteners = [];
let clearTimer = null;
let searchTimer = null;
let changedTimer = null;
let loadSeq = 0;

function pad(n) {
  return String(n).padStart(2, "0");
}

function fmtWhen(ms) {
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "—";
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function errText(e) {
  return String(e && e.message ? e.message : e);
}

async function load() {
  const seq = ++loadSeq;
  const query = keyword.value.trim();
  try {
    const [list, st] = await Promise.all([
      invoke("note_list", { query: query || null }),
      invoke("notes_status"),
    ]);
    if (seq !== loadSeq) return;
    rows.value = list || [];
    warning.value = (st && st.storage_warning) || "";
    total.value = Number(st && st.total) || 0;
  } catch (e) {
    if (seq === loadSeq) toast.show(errText(e), { kind: "error" });
  }
}

// 搜索走后端 `note_list(query)`：正文不随列表下发，前端只做展示。
watch(keyword, () => {
  if (searchTimer) clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    searchTimer = null;
    void load();
  }, 250);
});

async function newNote() {
  try {
    await invoke("note_new");
    await load();
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function openNote(row) {
  try {
    await invoke("note_open", { id: row.id });
    await load();
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

function onDelete(row) {
  if (!armed[row.id]) {
    armed[row.id] = true;
    armTimers.set(
      row.id,
      setTimeout(() => {
        delete armed[row.id];
        armTimers.delete(row.id);
      }, 3000),
    );
    return;
  }
  clearTimeout(armTimers.get(row.id));
  armTimers.delete(row.id);
  delete armed[row.id];
  invoke("note_delete", { id: row.id })
    .then(load)
    .catch((err) => toast.show(errText(err), { kind: "error" }));
}

function onFocus() {
  if (props.active) load();
}

// 只在便签页可见时刷新，避免后台编辑便签时反复重渲染隐藏列表。
watch(
  () => props.active,
  (visible) => {
    if (visible) void load();
  },
);

async function onClear() {
  if (!total.value) return;
  if (!clearArmed.value) {
    clearArmed.value = true;
    clearTimer = setTimeout(() => {
      clearArmed.value = false;
      clearTimer = null;
    }, 3000);
    return;
  }
  if (clearTimer) {
    clearTimeout(clearTimer);
    clearTimer = null;
  }
  clearArmed.value = false;
  try {
    const n = await invoke("note_clear");
    toast.show(t("main.notesCleared", { n }), { kind: "success" });
    await load();
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

onMounted(async () => {
  if (props.active) await load();
  window.addEventListener("focus", onFocus);
  try {
    const listen = window.__TAURI__.event.listen;
    unlisteners.push(
      await listen("notes:changed", () => {
        if (!props.active) return;
        // 后台保存可能连续触发，合并成一次刷新，避免切换菜单时正好在重渲染。
        if (changedTimer) clearTimeout(changedTimer);
        changedTimer = setTimeout(() => {
          changedTimer = null;
          void load();
        }, 250);
      }),
    );
    unlisteners.push(await listen("notes:limit", (ev) => toast.show(String(ev.payload), { kind: "error" })));
    unlisteners.push(await listen("notes:open-failed", (ev) => toast.show(String(ev.payload), { kind: "error" })));
  } catch {
    // 事件通道不可用时仍可切回窗口刷新
  }
});

onBeforeUnmount(() => {
  window.removeEventListener("focus", onFocus);
  for (const off of unlisteners) {
    try {
      off();
    } catch {
      // 窗口销毁后 unlisten 可能失败
    }
  }
  for (const timer of armTimers.values()) clearTimeout(timer);
  if (clearTimer) clearTimeout(clearTimer);
  if (searchTimer) clearTimeout(searchTimer);
  if (changedTimer) clearTimeout(changedTimer);
});
</script>

<template>
  <div id="notesView" class="main">
    <header class="head">
      <NavToggle />
      <h1>{{ $t("main.navNotes") }}</h1>
      <div class="tools">
        <span class="notes-total">
          {{ $t("main.notesTotal", { total }) }}
        </span>
        <button
          class="btn"
          :class="{ armed: clearArmed }"
          type="button"
          :disabled="!total"
          @click="onClear"
        >
          {{ clearArmed ? $t("main.notesConfirmClear") : $t("main.notesClear") }}
        </button>
        <button class="btn btn-primary" type="button" @click="newNote">
          {{ $t("main.notesNew") }}
        </button>
      </div>
    </header>

    <div class="tr-filters">
      <input
        v-model="keyword"
        class="tr-search"
        type="search"
        :placeholder="$t('main.notesSearch')"
      />
    </div>

    <div v-if="warning" class="notes-warning">
      <Icon name="alert" :size="14" />
      <span>{{ warning }}</span>
    </div>

    <div class="page-body">
      <div v-if="!rows.length" class="empty">
        <span class="empty-ico"><Icon name="note" :size="30" /></span>
        <span>{{ keyword.trim() ? $t("main.notesNoMatch") : $t("main.notesEmpty") }}</span>
      </div>

      <div v-else class="notes-list">
        <article v-for="row in rows" :key="row.id" class="notes-row">
          <div class="notes-main" @click="openNote(row)">
            <div class="notes-title">
              <span class="notes-title-text">{{ row.title || $t("main.notesBlank") }}</span>
            </div>
            <div class="notes-preview">{{ row.preview || $t("main.notesBlank") }}</div>
          </div>
          <div class="notes-foot">
            <span class="notes-time num">{{ fmtWhen(row.updated_ms) }}</span>
            <div class="tr-acts">
              <button class="btn" type="button" @click="openNote(row)">
                {{ $t("main.notesOpen") }}
              </button>
              <button
                class="btn"
                :class="{ armed: armed[row.id] }"
                type="button"
                @click="onDelete(row)"
              >
                {{ armed[row.id] ? $t("main.notesConfirmDelete") : $t("main.notesDelete") }}
              </button>
            </div>
          </div>
        </article>
      </div>
    </div>
  </div>
</template>

<style scoped>
.notes-total {
  align-self: center;
  color: var(--text-dim);
  font-size: var(--fs-xs);
  font-variant-numeric: tabular-nums;
}

.notes-warning {
  display: flex;
  align-items: center;
  gap: var(--sp-2);
  margin: 0 var(--sp-6) var(--sp-2);
  padding: 8px 12px;
  border: 1px solid var(--warn-border, var(--border-default));
  border-radius: var(--r-md);
  background: var(--warn-soft, var(--bg-panel));
  color: var(--text-muted);
  font-size: var(--fs-sm);
}

.notes-list {
  display: flex;
  flex-direction: column;
  gap: var(--sp-2);
}

.notes-row {
  padding: var(--sp-3) var(--sp-4);
  border: 1px solid var(--border-default);
  border-radius: var(--r-lg);
  background: var(--bg-panel);
}

.notes-main {
  cursor: pointer;
}

.notes-title {
  display: flex;
  align-items: center;
  gap: var(--sp-2);
  color: var(--text-primary);
  font-size: var(--fs-md);
  font-weight: 600;
}

.notes-title-text {
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
}

.notes-preview {
  margin-top: 4px;
  color: var(--text-muted);
  font-size: var(--fs-sm);
  line-height: 1.5;
  white-space: pre-wrap;
  word-break: break-word;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
}

.notes-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--sp-3);
  margin-top: var(--sp-2);
}

.notes-time {
  color: var(--text-dim);
  font-size: var(--fs-xs);
}
</style>
