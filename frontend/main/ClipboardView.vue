<script setup>
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import Icon from "../components/Icon.vue";
import NavToggle from "../components/NavToggle.vue";
import { useToast } from "../composables/useToast.js";
import { t } from "../i18n/index.js";

const toast = useToast();
const invoke = window.__TAURI__.core.invoke;

const entries = ref([]);
const keyword = ref("");
const page = ref(1);
const paused = ref(false);
const translating = reactive({});
const translations = reactive({});
const armed = reactive({});
const armTimers = new Map();
const clearArmed = ref(false);
let clearTimer = null;
let unlisten = null;
let loadSeq = 0;

const PAGE_SIZE = 20;

const filtered = computed(() => {
  const kw = keyword.value.trim().toLowerCase();
  if (!kw) return entries.value;
  return entries.value.filter((e) => e.text.toLowerCase().includes(kw));
});

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / PAGE_SIZE)));
const pageItems = computed(() =>
  filtered.value.slice((page.value - 1) * PAGE_SIZE, page.value * PAGE_SIZE),
);

watch(keyword, () => {
  page.value = 1;
});
watch(totalPages, (n) => {
  if (page.value > n) page.value = n;
});

function pad(n) {
  return String(n).padStart(2, "0");
}

function fmtWhen(ms) {
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "—";
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function dirOf(r) {
  return `${(r.from || "").toUpperCase()} → ${(r.to || "").toUpperCase()}`;
}

function errText(e) {
  return String(e && e.message ? e.message : e);
}

async function load() {
  const seq = ++loadSeq;
  try {
    const [list, st] = await Promise.all([
      invoke("clipboard_history_list"),
      invoke("clipboard_status"),
    ]);
    if (seq !== loadSeq) return;
    entries.value = list || [];
    paused.value = !!(st && st.paused);
  } catch (e) {
    if (seq === loadSeq) toast.show(errText(e), { kind: "error" });
  }
}

async function togglePause() {
  try {
    const st = await invoke("clipboard_set_paused", { paused: !paused.value });
    paused.value = !!(st && st.paused);
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function captureNow() {
  try {
    const ok = await invoke("clipboard_capture_now");
    if (ok) {
      toast.show(t("main.clipCaptured"), { kind: "success" });
      await load();
    } else {
      toast.show(t("main.clipCaptureEmpty"), { kind: "error" });
    }
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function copyText(text) {
  try {
    await invoke("copy_text", { text });
    toast.show(t("main.clipCopied"), { kind: "success" });
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function toggleTranslate(e) {
  if (translations[e.id]) {
    delete translations[e.id];
    return;
  }
  if (translating[e.id]) return;
  translating[e.id] = true;
  try {
    const r = await invoke("translate_text_only", { text: e.text });
    translations[e.id] = {
      dst: r.dst || "",
      from: r.from || "",
      to: r.to || "",
    };
  } catch (err) {
    toast.show(errText(err), { kind: "error" });
  } finally {
    delete translating[e.id];
  }
}

function onDelete(e) {
  if (!armed[e.id]) {
    armed[e.id] = true;
    armTimers.set(
      e.id,
      setTimeout(() => {
        delete armed[e.id];
        armTimers.delete(e.id);
      }, 3000),
    );
    return;
  }
  clearTimeout(armTimers.get(e.id));
  armTimers.delete(e.id);
  delete armed[e.id];
  invoke("clipboard_history_remove", { id: e.id })
    .then(load)
    .catch((err) => toast.show(errText(err), { kind: "error" }));
}

function onClear() {
  if (!entries.value.length) return;
  if (!clearArmed.value) {
    clearArmed.value = true;
    clearTimer = setTimeout(() => {
      clearArmed.value = false;
    }, 3000);
    return;
  }
  clearTimeout(clearTimer);
  clearArmed.value = false;
  invoke("clipboard_history_clear")
    .then(load)
    .catch((err) => toast.show(errText(err), { kind: "error" }));
}

onMounted(async () => {
  await load();
  try {
    unlisten = await window.__TAURI__.event.listen("clipboard:changed", () => load());
  } catch {
    // 事件通道不可用时仍可手动切页刷新
  }
});

onBeforeUnmount(() => {
  if (typeof unlisten === "function") unlisten();
  for (const timer of armTimers.values()) clearTimeout(timer);
  if (clearTimer) clearTimeout(clearTimer);
});
</script>

<template>
  <div id="clipboardView" class="main">
    <header class="head">
      <NavToggle />
      <h1>{{ $t("main.navClipboard") }}</h1>
      <div class="tools">
        <span class="tr-total">{{ $t("main.clipCount", { n: filtered.length }) }}</span>
        <button id="clipCapture" class="btn" type="button" @click="captureNow">
          {{ $t("main.clipCapture") }}
        </button>
        <button
          id="clipPause"
          class="btn"
          :class="{ on: paused }"
          type="button"
          @click="togglePause"
        >
          {{ paused ? $t("main.clipResume") : $t("main.clipPause") }}
        </button>
        <button
          id="clipClear"
          class="btn"
          :class="{ armed: clearArmed }"
          type="button"
          :disabled="!entries.length"
          @click="onClear"
        >
          {{ clearArmed ? $t("main.trConfirmClear") : $t("main.trClear") }}
        </button>
      </div>
    </header>

    <div v-if="paused" id="clipPaused" class="clip-paused">
      <Icon name="alert" :size="14" />
      <span>{{ $t("main.clipPausedHint") }}</span>
    </div>

    <div class="tr-filters">
      <input
        id="clipSearch"
        v-model="keyword"
        class="tr-search"
        type="search"
        :placeholder="$t('main.clipSearch')"
      />
    </div>

    <div class="page-body">
      <div v-if="!filtered.length" id="clipEmpty" class="empty">
        <span class="empty-ico"><Icon name="clipboard" :size="30" /></span>
        <span>{{ entries.length ? $t("main.trNoMatch") : $t("main.clipEmpty") }}</span>
      </div>

      <div v-else class="clip-list">
        <article v-for="e in pageItems" :key="e.id" class="clip-row">
          <div class="clip-text" :title="e.text">{{ e.text }}</div>
          <div class="clip-foot">
            <span class="clip-time num">{{ fmtWhen(e.at_ms) }}</span>
            <div class="tr-acts">
              <button class="btn" type="button" @click="copyText(e.text)">
                {{ $t("main.trCopy") }}
              </button>
              <button
                class="btn"
                :class="{ on: !!translations[e.id] }"
                type="button"
                :disabled="!!translating[e.id]"
                @click="toggleTranslate(e)"
              >
                {{
                  translating[e.id]
                    ? $t("main.trTranslating")
                    : translations[e.id]
                      ? $t("main.clipHide")
                      : $t("main.clipTranslate")
                }}
              </button>
              <button
                class="btn"
                :class="{ armed: armed[e.id] }"
                type="button"
                @click="onDelete(e)"
              >
                {{ armed[e.id] ? $t("main.confirmRemove") : $t("main.remove") }}
              </button>
            </div>
          </div>

          <div v-if="translations[e.id]" class="clip-trans">
            <div class="clip-trans-head">
              <span class="trf-dir">{{ dirOf(translations[e.id]) }}</span>
              <button class="btn" type="button" @click="copyText(translations[e.id].dst)">
                {{ $t("main.trCopy") }}
              </button>
            </div>
            <pre class="clip-trans-text">{{ translations[e.id].dst }}</pre>
          </div>
        </article>
      </div>

      <div v-if="totalPages > 1" class="tr-pager">
        <button class="btn" type="button" :disabled="page <= 1" @click="page--">
          {{ $t("main.hsPrev") }}
        </button>
        <span class="num">{{ $t("main.trPage", { page, pages: totalPages }) }}</span>
        <button class="btn" type="button" :disabled="page >= totalPages" @click="page++">
          {{ $t("main.hsNext") }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.clip-paused {
  display: flex;
  align-items: center;
  gap: var(--sp-2);
  margin: 0 var(--sp-6);
  padding: 8px 12px;
  border: 1px solid var(--warn-border, var(--border-default));
  border-radius: var(--r-md);
  background: var(--warn-soft, var(--bg-panel));
  color: var(--text-muted);
  font-size: var(--fs-sm);
}

.clip-list {
  display: flex;
  flex-direction: column;
  gap: var(--sp-2);
}

.clip-row {
  padding: var(--sp-3) var(--sp-4);
  border: 1px solid var(--border-default);
  border-radius: var(--r-lg);
  background: var(--bg-panel);
}

.clip-text {
  color: var(--text-primary);
  font-size: var(--fs-md);
  line-height: 1.55;
  white-space: pre-wrap;
  word-break: break-word;
  display: -webkit-box;
  -webkit-line-clamp: 4;
  -webkit-box-orient: vertical;
  overflow: hidden;
}

.clip-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--sp-3);
  margin-top: var(--sp-2);
}

.clip-time {
  color: var(--text-dim);
  font-size: var(--fs-xs);
}

.clip-trans {
  margin-top: var(--sp-3);
  padding-top: var(--sp-3);
  border-top: 1px solid var(--border-subtle);
}

.clip-trans-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--sp-3);
  margin-bottom: var(--sp-2);
}

.clip-trans-text {
  margin: 0;
  color: var(--text-primary);
  font-family: inherit;
  font-size: var(--fs-md);
  line-height: 1.6;
  white-space: pre-wrap;
  word-break: break-word;
}

.btn.on {
  border-color: var(--accent);
  color: var(--accent);
}
</style>
