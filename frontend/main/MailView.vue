<script setup>
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import Icon from "../components/Icon.vue";
import NavToggle from "../components/NavToggle.vue";
import { useToast } from "../composables/useToast.js";
import { t } from "../i18n/index.js";

const invoke = window.__TAURI__.core.invoke;
const toast = useToast();

const status = ref({ running: false, account_list: [], unread_total: 0, error: "" });
const accounts = computed(() => status.value.account_list || []);
const enabledAccounts = computed(() => accounts.value.filter((a) => a.enabled !== false));
const activeId = ref("");
const activeAccount = computed(() => accounts.value.find((a) => a.id === activeId.value));
const messages = ref([]);
const selected = ref(null);
const detail = ref(null);
const detailLoading = ref(false);
const listLoading = ref(false);
const mode = ref("inbox"); // inbox | compose | sent
const sent = ref([]);
const sending = ref(false);
const draft = reactive({ account: "", to: "", cc: "", subject: "", body: "" });

let unlisten = null;
let focusUnlisten = null;

function errText(e) {
  return String(e && e.message ? e.message : e);
}

function pad(n) {
  return String(n).padStart(2, "0");
}

function fmtWhen(ms) {
  if (!ms) return "";
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "";
  const now = new Date();
  if (d.toDateString() === now.toDateString()) {
    return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

function subjectOf(m) {
  return m.subject || t("main.mailNoSubject");
}

async function loadStatus() {
  try {
    status.value = await invoke("mail_status");
    if (!activeId.value || !accounts.value.some((a) => a.id === activeId.value)) {
      const first = enabledAccounts.value[0] || accounts.value[0];
      activeId.value = first ? first.id : "";
    }
    if (!draft.account) draft.account = activeId.value;
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function loadMessages() {
  if (!activeId.value) {
    messages.value = [];
    return;
  }
  const seq = ++loadSeq;
  listLoading.value = true;
  try {
    const list = await invoke("mail_messages", {
      account: activeId.value,
      offset: 0,
      limit: 100,
    });
    if (seq === loadSeq) messages.value = list || [];
  } catch (e) {
    if (seq === loadSeq) toast.show(errText(e), { kind: "error" });
  } finally {
    if (seq === loadSeq) listLoading.value = false;
  }
}

let loadSeq = 0;

async function selectAccount(id) {
  if (activeId.value === id) return;
  activeId.value = id;
  selected.value = null;
  detail.value = null;
  mode.value = "inbox";
  await loadMessages();
}

async function openMessage(m) {
  selected.value = m.uid;
  detailLoading.value = true;
  detail.value = null;
  try {
    detail.value = await invoke("mail_message", { account: activeId.value, uid: m.uid });
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  } finally {
    detailLoading.value = false;
  }
  if (m.unread && status.value.mark_read_on_open) {
    try {
      await invoke("mail_mark_read", { account: activeId.value, uid: m.uid });
      m.unread = false;
      const item = messages.value.find((x) => x.uid === m.uid);
      if (item) item.unread = false;
      loadStatus();
    } catch {
      // 标记已读失败不影响阅读；下次刷新还会显示未读。
    }
  }
}

async function refresh() {
  if (!activeId.value) return;
  try {
    await invoke("mail_refresh", { account: activeId.value });
    toast.show(t("main.mailRefreshing"), { kind: "success" });
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

function startCompose() {
  if (!enabledAccounts.value.length) {
    toast.show(t("main.mailNoAccounts"), { kind: "error" });
    return;
  }
  mode.value = "compose";
  draft.account = activeId.value || enabledAccounts.value[0].id;
  draft.to = "";
  draft.cc = "";
  draft.subject = "";
  draft.body = "";
}

async function sendDraft() {
  if (sending.value) return;
  if (!draft.to.trim()) {
    toast.show(t("main.mailNeedRecipient"), { kind: "error" });
    return;
  }
  if (!draft.subject.trim() && !draft.body.trim()) {
    toast.show(t("main.mailNeedContent"), { kind: "error" });
    return;
  }
  sending.value = true;
  try {
    const res = await invoke("mail_send", {
      draft: {
        account: draft.account,
        to: draft.to,
        cc: draft.cc,
        subject: draft.subject,
        body: draft.body,
      },
    });
    if (res && res.ok === false) {
      toast.show(res.error || t("main.mailSendFailed"), { kind: "error" });
      return;
    }
    toast.show(t("main.mailSendOk"), { kind: "success" });
    mode.value = "inbox";
    await loadMessages();
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  } finally {
    sending.value = false;
  }
}

async function loadSent() {
  try {
    sent.value = (await invoke("mail_sent_list", { limit: 100 })) || [];
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function showSent() {
  mode.value = "sent";
  selected.value = null;
  detail.value = null;
  await loadSent();
}

async function copyCode(code) {
  try {
    await invoke("mail_copy_code", { text: code });
    toast.show(t("main.mailCodeCopied"), { kind: "success" });
  } catch (e) {
    toast.show(errText(e), { kind: "error" });
  }
}

async function focusMail(payload) {
  if (!payload) return;
  if (payload.account && accounts.value.some((a) => a.id === payload.account)) {
    activeId.value = payload.account;
  }
  mode.value = "inbox";
  await loadMessages();
  const hit = messages.value.find((x) => x.uid === payload.uid);
  if (hit) await openMessage(hit);
  else if (payload.uid) {
    selected.value = payload.uid;
    try {
      detail.value = await invoke("mail_message", {
        account: activeId.value,
        uid: payload.uid,
      });
    } catch {
      // 通知对应的邮件可能已不在本地缓存，保持列表即可。
    }
  }
}

watch(activeId, () => {
  selected.value = null;
  detail.value = null;
});

onMounted(async () => {
  await loadStatus();
  await loadMessages();
  try {
    const pending = await invoke("take_pending_mail_focus");
    if (pending) await focusMail(pending);
  } catch {
    // 没有待聚焦邮件
  }
  try {
    unlisten = await window.__TAURI__.event.listen("mail:event", async (e) => {
      const p = e.payload || {};
      await loadStatus();
      if (mode.value === "inbox" && (!p.account || p.account === activeId.value)) {
        await loadMessages();
      }
      if (p.type === "error" && (!p.account || p.account === activeId.value)) {
        toast.show(`${t("main.mailSyncError")}: ${p.error || ""}`, { kind: "error" });
      }
    });
    focusUnlisten = await window.__TAURI__.event.listen("main:mail-focus", (e) => {
      focusMail(e.payload);
    });
  } catch {
    // 事件通道不可用时仍可手动刷新。
  }
});

onBeforeUnmount(() => {
  if (typeof unlisten === "function") unlisten();
  if (typeof focusUnlisten === "function") focusUnlisten();
});
</script>

<template>
  <div id="mailView" class="main">
    <header class="head">
      <NavToggle />
      <h1>{{ $t("main.navMail") }}</h1>
      <div class="tools">
        <span v-if="status.unread_total" class="mail-unread-total">
          {{ $t("main.mailUnreadOf", { n: status.unread_total }) }}
        </span>
        <button
          id="mailRefresh"
          class="btn"
          type="button"
          :disabled="!activeId"
          @click="refresh"
        >
          {{ $t("main.mailRefresh") }}
        </button>
        <button id="mailCompose" class="btn btn-primary" type="button" @click="startCompose">
          {{ $t("main.mailCompose") }}
        </button>
        <button
          id="mailSentTab"
          class="btn"
          :class="{ on: mode === 'sent' }"
          type="button"
          @click="showSent"
        >
          {{ $t("main.mailSent") }}
        </button>
      </div>
    </header>

    <div v-if="!accounts.length" class="page-body">
      <div id="mailNoAccounts" class="empty">
        <span class="empty-ico"><Icon name="mail" :size="30" /></span>
        <span>{{ $t("main.mailNoAccounts") }}</span>
      </div>
    </div>

    <div v-else class="mail-body">
      <aside class="mail-accounts">
        <button
          v-for="a in accounts"
          :key="a.id"
          class="mail-account"
          :class="{ active: a.id === activeId }"
          type="button"
          @click="selectAccount(a.id)"
        >
          <span class="mail-account-name">
            {{ a.name || a.email }}
            <span v-if="a.enabled === false" class="mail-tag">{{ $t("main.mailDisabled") }}</span>
          </span>
          <span class="mail-account-mail">{{ a.email }}</span>
          <span v-if="a.unread" class="mail-account-unread num">{{ a.unread }}</span>
        </button>
      </aside>

      <section class="mail-list">
        <div class="mail-list-head">
          <span>{{ mode === "sent" ? $t("main.mailSent") : $t("main.mailInbox") }}</span>
          <span v-if="!status.running" class="mail-off">{{ $t("main.mailStopped") }}</span>
        </div>

        <template v-if="mode === 'sent'">
          <div v-if="!sent.length" class="empty compact">
            <span>{{ $t("main.mailNoSent") }}</span>
          </div>
          <article v-for="s in sent" :key="s.id" class="mail-row">
            <div class="mail-row-main">
              <span class="mail-row-from">{{ $t("main.mailTo") }}: {{ s.to }}</span>
              <span class="mail-row-subject">{{ s.subject || $t("main.mailNoSubject") }}</span>
            </div>
            <span class="mail-row-time num">{{ fmtWhen(s.at_ms) }}</span>
          </article>
        </template>

        <template v-else>
          <div v-if="listLoading" class="mail-hint">{{ $t("common.loading") }}</div>
          <div v-else-if="!messages.length" class="empty compact">
            <span>{{ $t("main.mailNoMessages") }}</span>
          </div>
          <article
            v-for="m in messages"
            :key="m.uid"
            class="mail-row"
            :class="{ active: m.uid === selected, unread: m.unread }"
            @click="openMessage(m)"
          >
            <span class="mail-row-dot" :class="{ on: m.unread }"></span>
            <div class="mail-row-main">
              <span class="mail-row-from">{{ m.from || m.from_addr }}</span>
              <span class="mail-row-subject">{{ subjectOf(m) }}</span>
            </div>
            <span class="mail-row-time num">{{ fmtWhen(m.date_ms) }}</span>
          </article>
        </template>
      </section>

      <section class="mail-detail">
        <div v-if="mode === 'compose'" class="mail-compose">
          <div class="mail-compose-row">
            <label>{{ $t("main.mailFrom") }}</label>
            <select v-model="draft.account" class="input">
              <option v-for="a in enabledAccounts" :key="a.id" :value="a.id">
                {{ a.name || a.email }}
              </option>
            </select>
          </div>
          <div class="mail-compose-row">
            <label>{{ $t("main.mailTo") }}</label>
            <input v-model="draft.to" class="input" :placeholder="$t('main.mailToHint')" />
          </div>
          <div class="mail-compose-row">
            <label>{{ $t("main.mailCc") }}</label>
            <input v-model="draft.cc" class="input" :placeholder="$t('main.mailCcHint')" />
          </div>
          <div class="mail-compose-row">
            <label>{{ $t("main.mailSubject") }}</label>
            <input v-model="draft.subject" class="input" />
          </div>
          <textarea v-model="draft.body" class="mail-compose-body" spellcheck="false"></textarea>
          <div class="mail-compose-acts">
            <button class="btn" type="button" @click="mode = 'inbox'">
              {{ $t("common.cancel") }}
            </button>
            <button
              id="mailSend"
              class="btn btn-primary"
              type="button"
              :disabled="sending"
              @click="sendDraft"
            >
              {{ sending ? $t("main.mailSending") : $t("main.mailSend") }}
            </button>
          </div>
        </div>

        <div v-else-if="detailLoading" class="mail-hint">{{ $t("common.loading") }}</div>

        <article v-else-if="detail" class="mail-article">
          <h2 class="mail-subject">{{ subjectOf(detail) }}</h2>
          <div class="mail-meta">
            <span>{{ detail.from }}</span>
            <span class="num">{{ fmtWhen(detail.date_ms) }}</span>
          </div>
          <div v-if="detail.to" class="mail-meta sub">
            {{ $t("main.mailTo") }}: {{ detail.to }}
          </div>

          <div v-if="detail.otp && detail.otp.length" class="mail-otp">
            <span class="mail-otp-title">
              {{
                detail.otp.length > 1
                  ? $t("main.mailCodeMultiple")
                  : $t("main.mailCodeFound")
              }}
            </span>
            <button
              v-for="code in detail.otp"
              :key="code"
              class="btn mail-otp-code num"
              type="button"
              @click="copyCode(code)"
            >
              {{ code }}
            </button>
          </div>

          <div v-if="detail.too_large" class="mail-warn">{{ $t("main.mailTooLarge") }}</div>
          <div v-if="detail.parse_error" class="mail-warn">{{ $t("main.mailParseError") }}</div>
          <div v-if="detail.truncated" class="mail-warn">{{ $t("main.mailTruncated") }}</div>

          <pre class="mail-text">{{ detail.body }}</pre>
        </article>

        <div v-else class="empty compact">
          <span class="empty-ico"><Icon name="mail" :size="26" /></span>
          <span>{{ $t("main.mailSelectMessage") }}</span>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped>
.mail-body {
  display: grid;
  grid-template-columns: 150px minmax(180px, 240px) minmax(0, 1fr);
  min-height: 0;
  flex: 1 1 auto;
}

.mail-accounts {
  display: flex;
  flex-direction: column;
  gap: var(--sp-1);
  padding: var(--sp-3);
  border-right: 1px solid var(--border-default);
  overflow-y: auto;
}

.mail-account {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: var(--sp-2) var(--sp-3);
  border: 1px solid transparent;
  border-radius: var(--r-md);
  background: transparent;
  text-align: left;
  color: var(--text-primary);
  cursor: pointer;
}

.mail-account:hover {
  background: var(--bg-hover);
}

.mail-account.active {
  border-color: var(--accent);
  background: var(--accent-soft);
}

.mail-account-name {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: var(--fs-sm);
  font-weight: 600;
}

.mail-account-mail {
  font-size: var(--fs-xs);
  color: var(--text-muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.mail-account-unread {
  align-self: flex-start;
  min-width: 18px;
  padding: 0 5px;
  border-radius: 9px;
  background: var(--accent);
  color: var(--accent-contrast, #fff);
  font-size: 11px;
  text-align: center;
}

.mail-tag {
  padding: 0 5px;
  border-radius: var(--r-sm);
  background: var(--bg-hover);
  color: var(--text-muted);
  font-size: 10px;
  font-weight: 400;
}

.mail-list {
  display: flex;
  flex-direction: column;
  min-height: 0;
  border-right: 1px solid var(--border-default);
  overflow-y: auto;
}

.mail-list-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--sp-2) var(--sp-4);
  border-bottom: 1px solid var(--border-default);
  color: var(--text-muted);
  font-size: var(--fs-xs);
}

.mail-off {
  color: var(--warn, #c98a00);
}

.mail-row {
  display: flex;
  align-items: flex-start;
  gap: var(--sp-2);
  padding: var(--sp-3) var(--sp-4);
  border-bottom: 1px solid var(--border-subtle, var(--border-default));
  cursor: pointer;
}

.mail-row:hover {
  background: var(--bg-hover);
}

.mail-row.active {
  background: var(--accent-soft);
}

.mail-row-main {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
  flex: 1 1 auto;
}

.mail-row-from,
.mail-row-subject {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.mail-row-from {
  font-size: var(--fs-sm);
  color: var(--text-primary);
}

.mail-row-subject {
  font-size: var(--fs-sm);
  color: var(--text-muted);
}

.mail-row.unread .mail-row-from,
.mail-row.unread .mail-row-subject {
  font-weight: 600;
  color: var(--text-primary);
}

.mail-row-dot {
  width: 7px;
  height: 7px;
  margin-top: 6px;
  border-radius: 50%;
  background: transparent;
}

.mail-row-dot.on {
  background: var(--accent);
}

.mail-row-time {
  flex: 0 0 auto;
  color: var(--text-muted);
  font-size: var(--fs-xs);
}

.mail-detail {
  display: flex;
  flex-direction: column;
  min-height: 0;
  overflow-y: auto;
  padding: var(--sp-4) var(--sp-5);
}

.mail-article {
  display: flex;
  flex-direction: column;
  gap: var(--sp-2);
}

.mail-subject {
  margin: 0;
  font-size: var(--fs-lg);
  color: var(--text-primary);
}

.mail-meta {
  display: flex;
  justify-content: space-between;
  gap: var(--sp-3);
  color: var(--text-muted);
  font-size: var(--fs-sm);
}

.mail-meta.sub {
  justify-content: flex-start;
}

.mail-text {
  margin-top: var(--sp-3);
  white-space: pre-wrap;
  word-break: break-word;
  font-family: var(--font-ui);
  font-size: var(--fs-sm);
  line-height: 1.55;
  color: var(--text-primary);
}

.mail-otp {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--sp-2);
  padding: var(--sp-2) var(--sp-3);
  border: 1px solid var(--accent);
  border-radius: var(--r-md);
  background: var(--accent-soft);
}

.mail-otp-title {
  font-size: var(--fs-sm);
  color: var(--text-primary);
}

.mail-otp-code {
  font-size: var(--fs-md);
  letter-spacing: 1px;
}

.mail-warn {
  padding: var(--sp-2) var(--sp-3);
  border-radius: var(--r-md);
  background: var(--warn-soft, var(--bg-panel));
  color: var(--text-muted);
  font-size: var(--fs-sm);
}

.mail-compose {
  display: flex;
  flex-direction: column;
  gap: var(--sp-3);
  min-height: 0;
  flex: 1 1 auto;
}

.mail-compose-row {
  display: grid;
  grid-template-columns: 56px minmax(0, 1fr);
  align-items: center;
  gap: var(--sp-2);
}

.mail-compose-row label {
  color: var(--text-muted);
  font-size: var(--fs-sm);
}

.mail-compose-body {
  flex: 1 1 auto;
  min-height: 180px;
  padding: var(--sp-3);
  border: 1px solid var(--border-default);
  border-radius: var(--r-md);
  background: var(--bg-panel);
  color: var(--text-primary);
  font-family: var(--font-ui);
  font-size: var(--fs-sm);
  resize: vertical;
}

.mail-compose-acts {
  display: flex;
  justify-content: flex-end;
  gap: var(--sp-2);
}

.mail-hint {
  padding: var(--sp-4);
  color: var(--text-muted);
  font-size: var(--fs-sm);
  text-align: center;
}

.mail-unread-total {
  color: var(--accent);
  font-size: var(--fs-sm);
}

.empty.compact {
  padding: var(--sp-6) var(--sp-4);
  border: none;
  background: transparent;
}

.empty.compact .empty-ico {
  margin-bottom: var(--sp-2);
}
</style>
