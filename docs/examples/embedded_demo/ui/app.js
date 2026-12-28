(function () {
  "use strict";

  var logEl = document.getElementById("log");
  var tickEl = document.getElementById("tick");
  var textEl = document.getElementById("text");
  var ticks = 0;

  function say(message) {
    logEl.textContent = message;
  }

  function fail(prefix, error) {
    say(prefix + "：" + (error && error.message ? error.message : error));
  }

  // 切到对话/别的工具后 iframe 仍在跑；这个数字继续涨就说明没被卸载。
  setInterval(function () {
    ticks += 1;
    tickEl.textContent = String(ticks);
  }, 1000);

  document.getElementById("storage-set").addEventListener("click", function () {
    kivai.storage
      .set("ticks", String(ticks))
      .then(function () {
        say("已写入存储：ticks=" + ticks);
      })
      .catch(function (e) {
        fail("写入存储失败", e);
      });
  });

  document.getElementById("storage-get").addEventListener("click", function () {
    kivai.storage
      .get("ticks")
      .then(function (value) {
        say("存储里的 ticks=" + (value === null ? "（空）" : value));
      })
      .catch(function (e) {
        fail("读取存储失败", e);
      });
  });

  document.getElementById("title-tick").addEventListener("click", function () {
    var title = "内嵌示例 · " + ticks + " 秒";
    kivai.window
      .setTitle(title)
      .then(function (accepted) {
        document.title = accepted || title;
        say("标题已改成：" + (accepted || title) + "（看侧栏和主区域标题）");
      })
      .catch(function (e) {
        fail("改标题失败", e);
      });
  });

  document.getElementById("title-reset").addEventListener("click", function () {
    kivai.window
      .setTitle("内嵌示例")
      .then(function () {
        document.title = "内嵌示例";
        say("标题已恢复。");
      })
      .catch(function (e) {
        fail("改标题失败", e);
      });
  });

  document.getElementById("read-note").addEventListener("click", function () {
    kivai.action("read_note", {})
      .then(function (result) {
        say("读取成功：\n" + JSON.stringify(result, null, 2));
      })
      .catch(function (e) {
        fail("读取失败（notes/embedded-demo.md 可能还没写）", e);
      });
  });

  document.getElementById("write-note").addEventListener("click", function () {
    say("等待确认框…");
    kivai.action("write_note", { text: textEl.value })
      .then(function (result) {
        say("写入成功：\n" + JSON.stringify(result, null, 2));
      })
      .catch(function (e) {
        fail("写入失败或被拒绝", e);
      });
  });

  document.getElementById("close").addEventListener("click", function () {
    kivai.window.close().catch(function (e) {
      fail("关闭失败", e);
    });
  });
})();
