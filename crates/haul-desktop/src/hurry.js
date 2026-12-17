// Run before their own scripts in the pages a walk reaches after its first
// one (chromium.rs): the articles a shortener sends people through count
// down in the page itself, where nothing but the page's own timer holds the
// button back. Here that timer runs ten times as fast.
//
// Never on the site the walk set out from: a shortener's last page asks its
// server for the link, which refuses one asked for too soon. Where an
// article's server counts too, the walk comes to nothing and is walked again
// without this script.
//
// The clock stays as it is: a page that counts by it takes its time.
(() => {
  // The page itself, never its frames (see overlays.js).
  if (window !== window.top || !/^https?:$/.test(location.protocol)) return;
  const home = "__HAUL_HOME__";
  if (location.hostname === home || location.hostname.endsWith(`.${home}`)) return;
  const FASTER = 10;
  // A countdown's tick is a second. A wait without one is told in whole
  // seconds, five to sixty; shorter ones are a page's own working (a script
  // given time to load, an advert looked for).
  const tick = (ms) => ms >= 900 && ms <= 1100;
  const wait = (ms) => ms >= 5000 && ms <= 60000;
  const faster = (name, held) => {
    const set = window[name];
    window[name] = function (run, ms, ...rest) {
      if (!held(Number(ms))) return set.call(window, run, ms, ...rest);
      // Tells the walk that this page was hurried.
      performance.mark("hurried");
      return set.call(window, run, ms / FASTER, ...rest);
    };
  };
  faster("setInterval", tick);
  faster("setTimeout", (ms) => tick(ms) || wait(ms));
})();
