// Wording that depends on the OS. WebKitGTK's user agent says Linux; WebView2's says Windows.
export const isLinux = navigator.userAgent.includes("Linux");
export const OS = isLinux ? "Linux" : "Windows";
export const AUTOSTART = isLinux ? "Start project-mouse when I log in" : "Start project-mouse with Windows";
