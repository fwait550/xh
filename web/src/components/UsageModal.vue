<script setup lang="ts">
import { ref, watch } from "vue";
import { RefreshCw, X, Gauge } from "lucide-vue-next";
import { t, label } from "../i18n";
import {
  rpc,
  type UsageReport,
  type UsageRpcReply,
} from "../sync";

const props = defineProps<{
  open: boolean;
  provider?: string;
}>();

const emit = defineEmits<{
  close: [];
}>();

const dialog = ref<HTMLDialogElement>();
const loading = ref(false);
const error = ref("");
const report = ref<UsageReport | null>(null);

async function fetchUsage() {
  loading.value = true;
  error.value = "";
  try {
    const reply = await rpc<UsageRpcReply>({
      op: "usage",
      ...(props.provider ? { provider: props.provider } : {}),
    });
    if (reply?.type === "usage" && reply.report) {
      report.value = reply.report;
    } else {
      error.value = "Unexpected usage response";
    }
  } catch (e) {
    error.value = label((e as Error).message || "Failed to load usage");
  } finally {
    loading.value = false;
  }
}

watch(
  () => [props.open, props.provider] as const,
  ([isOpen]) => {
    if (isOpen) {
      if (dialog.value && !dialog.value.open) dialog.value.showModal();
      void fetchUsage();
    } else if (dialog.value?.open) {
      dialog.value.close();
    }
  },
  { immediate: true },
);

function formatPercent(v?: number): string {
  if (v == null || !Number.isFinite(v)) return "-";
  if (v === 0) return "0%";
  if (v >= 100) return `${Math.round(v)}%`;
  if (v < 0.05) return "<0.1%";
  const rounded = Math.round(v * 10) / 10;
  return Number.isInteger(rounded) ? `${rounded}%` : `${rounded.toFixed(1)}%`;
}

function formatReset(ms?: number): string {
  if (!ms) return "";
  const diff = ms - Date.now();
  if (diff <= 0) return t("resets soon");
  const mins = Math.ceil(diff / 60_000);
  const days = Math.floor(mins / (60 * 24));
  const hours = Math.floor((mins % (60 * 24)) / 60);
  const remMins = mins % 60;
  if (days > 0) return hours > 0 ? `resets in ${days}d ${hours}h` : `resets in ${days}d`;
  if (hours > 0) return remMins > 0 ? `resets in ${hours}h ${remMins}m` : `resets in ${hours}h`;
  return `resets in ${remMins}m`;
}
</script>

<template>
  <dialog
    ref="dialog"
    class="usage-dialog"
    @cancel.prevent="emit('close')"
    @click.self="emit('close')"
  >
    <div class="usage-panel">
      <header class="usage-header">
        <div class="usage-title">
          <Gauge :size="16" />
          <h3>
            {{
              provider
                ? `${t("Usage")} · ${provider}`
                : t("Account Usage & Quota")
            }}
          </h3>
        </div>
        <div class="usage-actions">
          <button
            type="button"
            class="icon-btn"
            :disabled="loading"
            :title="t('Refresh')"
            @click="fetchUsage"
          >
            <RefreshCw :size="15" :class="{ spin: loading }" />
          </button>
          <button
            type="button"
            class="icon-btn"
            :title="t('Close')"
            @click="emit('close')"
          >
            <X :size="16" />
          </button>
        </div>
      </header>

      <div class="usage-body">
        <p v-if="error" class="usage-error" role="alert">{{ error }}</p>
        <p v-else-if="loading && !report" class="usage-muted">
          {{ t("Loading remote quota from signed-in accounts…") }}
        </p>
        <p
          v-else-if="report && report.providers.length === 0"
          class="usage-muted"
        >
          {{
            t(
              "No signed-in accounts with remote quota reporting. Sign in with an account first.",
            )
          }}
        </p>
        <div v-else-if="report" class="usage-list">
          <section
            v-for="item in report.providers"
            :key="item.provider"
            class="usage-card"
          >
            <div class="card-head">
              <span class="prov-tag">[{{ item.provider }}]</span>
              <strong>{{ item.provider_name }}</strong>
              <span v-if="item.plan" class="badge">{{ item.plan }}</span>
              <span v-if="item.account" class="account">{{
                item.account
              }}</span>
            </div>
            <p v-if="item.status !== 'ok'" class="usage-warn">
              {{ item.error || item.status }}
            </p>
            <template v-else>
              <p v-if="item.credits" class="credits">{{ item.credits }}</p>
              <div
                v-for="w in item.windows"
                :key="w.label"
                class="window-row"
              >
                <div class="window-meta">
                  <span class="window-label">{{ w.label }}</span>
                  <span class="window-stats">
                    <template v-if="w.used_percent != null">
                      {{ formatPercent(w.used_percent) }} used ({{
                        formatPercent(
                          w.remaining_percent ??
                            Math.max(0, 100 - w.used_percent),
                        )
                      }}
                      left)
                    </template>
                    <template v-if="w.detail"> · {{ w.detail }}</template>
                    <template v-if="w.resets_at_ms">
                      · {{ formatReset(w.resets_at_ms) }}</template
                    >
                  </span>
                </div>
                <div v-if="w.used_percent != null" class="bar-track">
                  <div
                    class="bar-fill"
                    :class="{
                      warn: w.used_percent >= 80 && w.used_percent < 95,
                      danger: w.limit_reached || w.used_percent >= 95,
                    }"
                    :style="{
                      width: `${Math.min(100, Math.max(0, w.used_percent))}%`,
                    }"
                  />
                </div>
              </div>
              <div v-if="item.breakdown.length" class="breakdown">
                <span
                  v-for="b in item.breakdown"
                  :key="b.label"
                  class="breakdown-pill"
                >
                  {{ b.label }} · {{ b.value }}
                </span>
              </div>
            </template>
          </section>
        </div>
      </div>
    </div>
  </dialog>
</template>

<style scoped>
.usage-dialog {
  padding: 0;
  border: 1px solid var(--border, rgba(140, 143, 161, 0.28));
  border-radius: 12px;
  background: var(--surface, #1e1e2e);
  color: var(--text, #cdd6f4);
  width: min(560px, calc(100vw - 24px));
  max-height: min(76vh, 640px);
}
.usage-dialog::backdrop {
  background: rgba(0, 0, 0, 0.45);
}
.usage-panel {
  display: flex;
  flex-direction: column;
  max-height: min(76vh, 640px);
}
.usage-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 12px 16px;
  border-bottom: 1px solid var(--border, rgba(140, 143, 161, 0.2));
}
.usage-title {
  display: flex;
  align-items: center;
  gap: 8px;
}
.usage-title h3 {
  margin: 0;
  font-size: 14px;
  font-weight: 600;
}
.usage-actions {
  display: flex;
  gap: 6px;
}
.icon-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: inherit;
  cursor: pointer;
}
.icon-btn:hover {
  background: rgba(140, 143, 161, 0.16);
}
.usage-body {
  padding: 14px 16px;
  overflow: auto;
}
.usage-list {
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.usage-card {
  padding: 12px;
  border-radius: 8px;
  border: 1px solid var(--border, rgba(140, 143, 161, 0.2));
  background: var(--bg-elevated, rgba(140, 143, 161, 0.06));
}
.card-head {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  margin-bottom: 8px;
  font-size: 13px;
}
.prov-tag {
  color: var(--accent, #89b4fa);
  font-family: var(--mono, monospace);
  font-weight: 600;
}
.badge {
  font-size: 11px;
  padding: 1px 6px;
  border-radius: 999px;
  background: rgba(137, 180, 250, 0.16);
  color: var(--accent, #89b4fa);
}
.account {
  font-size: 12px;
  opacity: 0.7;
}
.credits {
  margin: 0 0 8px;
  font-size: 12px;
}
.window-row {
  margin-bottom: 8px;
}
.window-meta {
  display: flex;
  justify-content: space-between;
  gap: 8px;
  font-size: 12px;
  margin-bottom: 4px;
}
.window-label {
  font-weight: 500;
}
.window-stats {
  opacity: 0.85;
  text-align: right;
}
.bar-track {
  height: 6px;
  border-radius: 999px;
  background: rgba(140, 143, 161, 0.22);
  overflow: hidden;
}
.bar-fill {
  height: 100%;
  border-radius: 999px;
  background: var(--accent, #89b4fa);
  transition: width 160ms ease;
}
.bar-fill.warn {
  background: #f9e2af;
}
.bar-fill.danger {
  background: #f38ba8;
}
.breakdown {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin-top: 8px;
}
.breakdown-pill {
  font-size: 11px;
  padding: 2px 7px;
  border-radius: 6px;
  background: rgba(140, 143, 161, 0.14);
}
.usage-muted {
  margin: 0;
  font-size: 13px;
  opacity: 0.75;
}
.usage-error {
  margin: 0;
  font-size: 13px;
  color: #f38ba8;
}
.usage-warn {
  margin: 0;
  font-size: 12px;
  color: #fab387;
}
.spin {
  animation: usage-spin 1s linear infinite;
}
@keyframes usage-spin {
  from {
    transform: rotate(0deg);
  }
  to {
    transform: rotate(360deg);
  }
}
</style>
