<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import Icon from "../components/Icon.vue";
import { t } from "../i18n/index.js";
import { createNoteController, startGeometryReporter } from "./controller.js";

const invoke = window.__TAURI__.core.invoke;
const win = window.__TAURI__.window.getCurrentWindow();
const noteId = String(win.label || "").startsWith("note-") ? win.label.slice(5) : "";

const title = ref("");
const body = ref("");
const pinned = ref(false);
const status = ref("saved");
const errorText = ref("");
const titleEl = ref(null);

let controller = null;
let stopGeometry = null;
let unlistenClose = null;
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

const statusText = computed(() => {
  if (status.value === "saving") return t("notes.saving");
  if (status.value === "error") return t("notes.saveFailed");
  return t("notes.saved");
});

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

async function togglePin() {
  try {
    pinned.value = await invoke("note_toggle_pin", { id: noteId });
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
  }
}

async function newNote() {
  try {
    await invoke("note_new");
  } catch (e) {
    window.alert(String(e && e.message ? e.message : e));
  }
}

async function requestClose() {
  if (closing) return;
  closing = true;
  const ok = await controller.flush({ force: true });
  if (!ok && !window.confirm(t("notes.saveFailedConfirm"))) {
    closing = false;
    return;
  }
  try {
    await invoke("note_close", { id: noteId });
  } catch (e) {
    closing = false;
    errorText.value = String(e && e.message ? e.message : e);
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

onMounted(async () => {
  try {
    const note = await invoke("note_get", { id: noteId });
    title.value = note.title || "";
    body.value = note.body || "";
    pinned.value = !!note.pinned;
  } catch (e) {
    errorText.value = String(e && e.message ? e.message : e);
  }

  controller = createNoteController({
    invoke,
    id: noteId,
    getValues: values,
    onStatus,
  });
  stopGeometry = startGeometryReporter({ invoke, id: noteId, win });

  try {
    unlistenClose = await win.onCloseRequested(async (event) => {
      event.preventDefault();
      await requestClose();
    });
  } catch {
    // 事件通道不可用时仍可用关闭按钮
  }

  window.addEventListener("blur", flushOnBlur);
  document.addEventListener("visibilitychange", flushOnHidden);

  await nextTick();
  await invoke("window_ready").catch(() => {});
  titleEl.value?.focus();
});

onBeforeUnmount(() => {
  window.removeEventListener("blur", flushOnBlur);
  document.removeEventListener("visibilitychange", flushOnHidden);
  if (typeof unlistenClose === "function") unlistenClose();
  if (typeof stopGeometry === "function") stopGeometry();
});
</script>

<template>
  <div class="note-win">
    <header class="note-bar" data-tauri-drag-region>
      <span class="note-mark" data-tauri-drag-region>
        <Icon name="note" :size="14" />
      </span>
      <input
        ref="titleEl"
        v-model="title"
        class="note-title"
        type="text"
        maxlength="200"
        :placeholder="$t('notes.titlePlaceholder')"
        @input="onInput"
      />
      <div class="note-actions">
        <button
          type="button"
          class="note-btn"
          :class="{ on: pinned }"
          :title="pinned ? $t('notes.unpin') : $t('notes.pin')"
          :aria-label="pinned ? $t('notes.unpin') : $t('notes.pin')"
          @click="togglePin"
        >
          <Icon name="pin" :size="14" />
        </button>
        <button
          type="button"
          class="note-btn"
          :title="$t('notes.new')"
          :aria-label="$t('notes.new')"
          @click="newNote"
        >
          <Icon name="plus" :size="14" />
        </button>
        <button
          type="button"
          class="note-btn close"
          :title="$t('notes.close')"
          :aria-label="$t('notes.close')"
          @click="requestClose"
        >
          <Icon name="close" :size="14" />
        </button>
      </div>
    </header>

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
  </div>
</template>
