import "../shared/contextmenu.js";
import { createVextoApp } from "../app.js";
import NoteApp from "../note/App.vue";
import { useTheme } from "../composables/useTheme.js";
import { initI18n } from "../i18n/index.js";

await initI18n({ titleKey: "notes.windowTitle", reloadOnChange: true });

const theme = useTheme();
await theme.init();

createVextoApp(NoteApp).mount("#app");
