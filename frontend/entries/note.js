import "../shared/contextmenu.js";
import { createVextoApp } from "../app.js";
import NoteApp from "../note/App.vue";
import { initI18n } from "../i18n/index.js";

await initI18n({ titleKey: "main.navNotes", reloadOnChange: true });

createVextoApp(NoteApp).mount("#app");
