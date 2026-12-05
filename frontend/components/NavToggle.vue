<script setup>
import { inject } from "vue";
import Icon from "./Icon.vue";

const nav = inject("navToggle", null);
</script>

<template>
  <button
    v-if="nav"
    class="nav-toggle"
    type="button"
    :title="nav.collapsed.value ? $t('main.navExpand') : $t('main.navCollapse')"
    :aria-label="nav.collapsed.value ? $t('main.navExpand') : $t('main.navCollapse')"
    @click="nav.toggle()"
  >
    <Icon :name="nav.collapsed.value ? 'panel-open' : 'panel-close'" :size="16" />
  </button>
</template>
