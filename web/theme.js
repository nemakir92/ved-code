// Apply the saved or system theme before the page paints.
(function () {
  var t = null;
  try { t = localStorage.getItem("vmax-theme"); } catch (e) {}
  if (t !== "light" && t !== "dark") {
    t = window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  }
  document.documentElement.setAttribute("data-theme", t);
})();
