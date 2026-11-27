// Page text in Spanish (Rioplatense) and English. Same API as Kosmik Voice and Kosmik Layouts.
const ES = {
  "look.title": "Aspecto",
  "look.studio": "Estudio",
  "look.daylight": "Claro",
  "look.pixel": "Pixel",
  "lang.group": "Idioma",
  "html.sections": "Secciones",
  "html.appearance": "Aspecto e idioma",
  "update.title": "Hay una actualización de Kosmik Stagehand.",
  "update.version": "Versión {version}.",
  "update.how": "Kosmik Stagehand la instala y se reinicia solo. Tus programas y perfiles se conservan.",
  "update.howDownload": "Descargá el instalador nuevo y ejecutalo. Tus programas y perfiles se conservan.",
  "update.install": "Instalar ahora",
  "update.retry": "Reintentar",
  "update.failed": "No se pudo instalar. Reintentá, o descargá el instalador y ejecutalo.",
  "update.changes": "Ver qué cambió",
  "update.download": "Descargar",
  "update.dismiss": "Ocultar",
  "update.installing": "Instalando la versión {version}…",
  "update.restarting": "Kosmik Stagehand se reinicia solo en unos segundos; esta página se recarga sola.",
  "tab.status": "Estado",
  "tab.programs": "Programas",
  "tab.check": "Chequeo",
  "tab.settings": "Ajustes",
  "app.offline": "Kosmik Stagehand no responde",
  "obs.running": "OBS abierto",
  "obs.closed": "OBS cerrado",
  "status.title": "Tus programas",
  "status.empty": "Todavía no hay nada para mostrar.",
  "programs.title": "Programas para arrancar",
  "check.title": "Chequeo antes de salir en vivo",
  "settings.title": "Ajustes",
};

const EN = {
  "look.title": "Look",
  "look.studio": "Studio",
  "look.daylight": "Daylight",
  "look.pixel": "Pixel",
  "lang.group": "Language",
  "html.sections": "Sections",
  "html.appearance": "Look and language",
  "update.title": "A Kosmik Stagehand update is available.",
  "update.version": "Version {version}.",
  "update.how": "Kosmik Stagehand installs it and restarts by itself. Your programs and profiles are kept.",
  "update.howDownload": "Download the new installer and run it. Your programs and profiles are kept.",
  "update.install": "Install now",
  "update.retry": "Try again",
  "update.failed": "It couldn't be installed. Try again, or download the installer and run it.",
  "update.changes": "See what changed",
  "update.download": "Download",
  "update.dismiss": "Hide",
  "update.installing": "Installing version {version}…",
  "update.restarting": "Kosmik Stagehand restarts by itself in a few seconds; this page reloads by itself.",
  "tab.status": "Status",
  "tab.programs": "Programs",
  "tab.check": "Pre-flight",
  "tab.settings": "Settings",
  "app.offline": "Kosmik Stagehand isn't answering",
  "obs.running": "OBS is open",
  "obs.closed": "OBS is closed",
  "status.title": "Your programs",
  "status.empty": "Nothing to show yet.",
  "programs.title": "Programs to start",
  "check.title": "Pre-flight check",
  "settings.title": "Settings",
};

const DICTS = { es: ES, en: EN };
const KEY = "sh-lang";
let lang = "en";

/** Stored choice, else the browser's languages (Spanish if any of them is Spanish). */
export function initialLanguage() {
  try {
    const stored = localStorage.getItem(KEY);
    if (DICTS[stored]) return stored;
  } catch {
    // storage blocked: follow the browser
  }
  const wanted = navigator.languages?.length ? navigator.languages : [navigator.language];
  return wanted.some((l) => String(l).toLowerCase().startsWith("es")) ? "es" : "en";
}

export function setLanguage(next, remember = false) {
  lang = DICTS[next] ? next : "en";
  document.documentElement.lang = lang;
  if (remember) {
    try {
      localStorage.setItem(KEY, lang);
    } catch {
      // not remembered
    }
  }
}

export const getLanguage = () => lang;

export function t(key, params = {}) {
  const s = DICTS[lang][key] ?? EN[key] ?? key;
  return s.replace(/\{(\w+)\}/g, (m, k) => (params[k] !== undefined ? String(params[k]) : m));
}

/** True when the key exists (used for server reasons that may be new). */
export const has = (key) => key in DICTS[lang] || key in EN;
