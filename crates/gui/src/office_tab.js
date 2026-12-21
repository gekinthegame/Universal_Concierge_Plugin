// The Office tab of the Concierge window (HOMESTEAD_OFFICE_PLAN.md).
// The Homestead Office is its own page (/office). The tab frames it while it is open and
// removes the frame on leaving, so the page asks for the room only then. The tab also says
// how many messages wait for the owner, across every project room.
(function () {
  "use strict";
  var MAIL_MS = 15000;
  var tab = document.querySelector('.tab[data-view="office"]');
  var viewport = document.getElementById("office-viewport");
  if (!tab || !viewport) return;

  function showMail() {
    fetch("/api/coord/owner/mail", { headers: { Accept: "application/json" } }).then(function (res) {
      return res.ok ? res.json() : { unread: 0 };
    }).then(function (mail) {
      var waiting = Number(mail.unread) || 0;
      tab.textContent = waiting ? "Office (" + waiting + ")" : "Office";
      tab.title = waiting ? waiting + " unread for you in the project rooms" : "";
    }).catch(function () {
      // The count is left as it was, and the tab says it may be out of date.
      tab.title = "The unread count could not be read just now.";
    });
  }

  function showOffice(open) {
    if (open === Boolean(viewport.firstChild)) return;
    if (!open) { viewport.replaceChildren(); return; }
    var frame = document.createElement("iframe");
    frame.src = "/office"; frame.title = "Homestead Office";
    frame.style.cssText = "width:100%;height:100%;min-height:520px;border:0;display:block;";
    viewport.append(frame);
  }

  document.querySelectorAll(".tab").forEach(function (button) {
    button.addEventListener("click", function () { showOffice(button === tab); });
  });
  showMail();
  setInterval(showMail, MAIL_MS);
})();
