<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, provide, ref, watch } from "vue";
import TitleBar from "../components/TitleBar.vue";
import Icon from "../components/Icon.vue";
import NavToggle from "../components/NavToggle.vue";
import ToastHost from "../components/ToastHost.vue";
import DownloadList from "./DownloadList.vue";
import TransferView from "./TransferView.vue";
import TranslateView from "./TranslateView.vue";
import ScreenshotView from "./ScreenshotView.vue";
import ClipboardView from "./ClipboardView.vue";
import NotesView from "./NotesView.vue";
import MailView from "./MailView.vue";
import TransferProgress from "./TransferProgress.vue";
import IncomingConfirm from "./IncomingConfirm.vue";
import { useToast } from "../composables/useToast.js";
import { t } from "../i18n/index.js";
import { useDownloads } from "./useDownloads.js";
import { fmtSpeed } from "./format.js";
import { useTransfer } from "./useTransfer.js";
import { MAIN_TOOLS, useTools } from "./useTools.js";

const toast = useToast();
const downloads = useDownloads();
const tools = useTools();

const view = ref("");
const pendingView = ref("");
let viewTimer = null;
const activeView = computed(() => pendingView.value || view.value);
const sub = ref("send");
const tb = ref(null);
const navCollapsed = ref(localStorage.getItem("vexto.navCollapsed") === "1");

function toggleNav() {
  navCollapsed.value = !navCollapsed.value;
  localStorage.setItem("vexto.navCollapsed", navCollapsed.value ? "1" : "0");
}
const mailUnread = ref(0);

function applyView(next) {
  if (viewTimer) {
    clearTimeout(viewTimer);
    viewTimer = null;
  }
  pendingView.value = next;
  view.value = next;
  if (next === "transfer") transfer.onSub(sub.value);
}

/* 打开时落在第一个可见工具；当前工具被停用（或深链指向未启用工具）时也落到第一个；
 * 全部停用时清空视图，交给空态兜底。 */
function ensureVisible() {
  if (!tools.visible.value.length) {
    pendingView.value = "";
    view.value = "";
    return;
  }
  if (!view.value || !tools.isVisible(view.value)) {
    applyView(tools.visible.value[0].id);
  }
}

function setView(next) {
  if (!MAIN_TOOLS.some((tool) => tool.id === next)) return;
  if (!tools.isVisible(next)) {
    ensureVisible();
    return;
  }
  // 快速连点时只渲染最后一个视图，避免中间页面的渲染排队造成卡顿。
  pendingView.value = next;
  if (viewTimer) clearTimeout(viewTimer);
  viewTimer = setTimeout(() => {
    viewTimer = null;
    const target = pendingView.value;
    view.value = target;
    if (target === "transfer") {
      transfer.onSub(sub.value);
    }
  }, 70);
}

function setSub(next) {
  sub.value = next;
  transfer.onSub(next);
}

const transfer = useTransfer({ toast, setView, setSub });

provide("downloads", downloads);
provide("transfer", transfer);
provide("navToggle", { collapsed: navCollapsed, toggle: toggleNav });

const speedText = computed(() =>
  t("main.sideSpeed", {
    down: fmtSpeed(downloads.global.value.download_speed || 0),
    up: fmtSpeed(downloads.global.value.upload_speed || 0),
  }),
);

const title = computed(() => t("main.windowTitle"));

watch(
  () => downloads.filter.value,
  (cat) => {
    if (cat === "github") transfer.closeHistoryMenu();
  },
);

let unlistenSwitch = null;
let unlistenMail = null;

function switchTo(next) {
  if (typeof next !== "string") return;
  if (!MAIN_TOOLS.some((tool) => tool.id === next)) return;
  if (!tools.isVisible(next)) return;
  setView(next);
  if (next === "transfer") setSub("send");
}

function openSettings() {
  window.__TAURI__.core
    .invoke("open_settings_cmd")
    .catch((e) => toast.show(String(e && e.message ? e.message : e), { kind: "error" }));
}

function openToolSettings() {
  window.__TAURI__.core
    .invoke("open_tool_settings")
    .catch((e) => toast.show(String(e && e.message ? e.message : e), { kind: "error" }));
}

async function refreshMailUnread() {
  try {
    const st = await window.__TAURI__.core.invoke("mail_status");
    mailUnread.value = (st && st.unread_total) || 0;
  } catch {
    mailUnread.value = 0;
  }
}

async function onFocus() {
  await tools.refresh();
  ensureVisible();
  refreshMailUnread();
}

onMounted(async () => {
  document.addEventListener("click", transfer.closeHistoryMenu);
  window.addEventListener("focus", onFocus);
  await tools.refresh();
  ensureVisible();
  await downloads.init();
  // 传输模块的首次拉取可能较慢，不让它拖住首帧显示（legacy 也是异步初始化）。
  transfer.init();
  refreshMailUnread();
  unlistenSwitch = await window.__TAURI__.event.listen("main:switch-view", (ev) => {
    switchTo(ev.payload);
  });
  unlistenMail = await window.__TAURI__.event.listen("mail:event", () => {
    refreshMailUnread();
  });
  await nextTick();
  tb.value?.reveal();
});

onBeforeUnmount(() => {
  window.removeEventListener("focus", onFocus);
  if (unlistenSwitch) unlistenSwitch();
  if (unlistenMail) unlistenMail();
});
</script>

<template>
  <div class="win">
    <TitleBar ref="tb" :title="title">
      <template #actions>
        <button
          type="button"
          class="tb-btn"
          :title="$t('common.openSettings')"
          :aria-label="$t('common.openSettings')"
          @click="openSettings"
        >
          <Icon name="gear" :size="14" />
        </button>
      </template>
    </TitleBar>

    <div class="app">
      <aside class="side" :class="{ collapsed: navCollapsed }">
        <nav class="nav">
          <button
            v-for="tool in tools.visible.value"
            :key="tool.id"
            class="nav-item"
            :class="{ active: activeView === tool.id }"
            :title="$t(tool.labelKey)"
            type="button"
            @click="setView(tool.id)"
          >
            <span class="nav-ico"><Icon :name="tool.icon" :size="20" /></span>
            <span class="nav-label">{{ $t(tool.labelKey) }}</span>
            <span
              v-if="tool.id === 'download'"
              class="nav-badge"
              :class="{ hidden: !downloads.counts.value.running }"
              :title="$t('main.runningCount')"
            >
              {{ downloads.counts.value.running }}
            </span>
            <span
              v-if="tool.id === 'mail'"
              class="nav-badge"
              :class="{ hidden: !mailUnread }"
              :title="$t('main.mailUnreadOf', { n: mailUnread })"
            >
              {{ mailUnread }}
            </span>
          </button>
        </nav>

        <div class="side-foot">
          <span id="global" class="num">{{ speedText }}</span>
        </div>
      </aside>

      <div v-if="!tools.visible.value.length" id="noTools" class="main">
        <header class="head">
          <NavToggle />
          <h1>{{ $t("main.noToolsTitle") }}</h1>
        </header>
        <div class="page-body">
          <div class="empty no-tools">
            <span class="empty-ico"><Icon name="gear" :size="30" /></span>
            <span>{{ $t("main.noToolsBody") }}</span>
            <button class="btn btn-primary" type="button" @click="openToolSettings">
              {{ $t("main.noToolsAction") }}
            </button>
          </div>
        </div>
      </div>

      <template v-else>
        <DownloadList v-show="view === 'download'" />
        <TransferView v-show="view === 'transfer'" :sub="sub" @update:sub="setSub" />
        <TranslateView v-show="view === 'translate'" />
        <ScreenshotView v-show="view === 'screenshot'" />
        <ClipboardView v-show="view === 'clipboard'" />
        <NotesView v-show="view === 'notes'" :active="view === 'notes'" />
        <MailView v-show="view === 'mail'" />
      </template>
    </div>

    <TransferProgress />
    <IncomingConfirm />
    <ToastHost />
  </div>
</template>

<style scoped>
.no-tools {
  flex: 1 1 auto;
}
</style>
