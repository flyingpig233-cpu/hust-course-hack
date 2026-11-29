// Injected into the isolated Zhihuishu exam webview for a webview-driven
// attempt (`#/webExamList/dohomework/...`).
//
// Why this exists: the platform blocks direct API attempts with a slider
// captcha (`student/doHomework` -> code -12). This script therefore lets the
// user complete the captcha manually in the window, then:
//   1. reads the paper questions from the DOM,
//   2. asks the Rust backend for the answer bank plan
//      (`zhs_exam_webview_plan`, answers keyed by question id),
//   3. after an explicit 「开始自动作答」 click, clicks the correct option text,
//      advances with 下一题 / 保存并下一题, and finally 提交作业 + confirm,
//   4. reports back (`zhs_exam_webview_submitted`) so Rust re-reads the score
//      and persists full-score answers into the local bank.
//
// It never answers when the plan is incomplete and never starts on its own: the
// user has to click the start button after checking the plan summary.

(function () {
  'use strict';

  var CTX = window.__ZHS_EXAM_CTX__ || {};
  if (window.__ZHS_ATTEMPT__) {
    return;
  }
  var A = {
    running: false,
    stopped: false,
    planned: false,
    questions: [],
    plan: null,
    /** Question the initial plan was made for. */
    plannedIds: {},
    /** A strict run stopped on a question without an answer. */
    strictBlocked: false,
  };
  window.__ZHS_ATTEMPT__ = A;

  function sleep(ms) {
    return new Promise(function (resolve) {
      setTimeout(resolve, ms);
    });
  }

  function rand(min, max) {
    return min + Math.floor(Math.random() * (max - min + 1));
  }

  function clean(text) {
    return String(text == null ? '' : text)
      .replace(/\s+/g, ' ')
      .trim();
  }

  function norm(text) {
    return clean(text)
      .replace(/[\s，。；：、（）()"'“”‘’？！?!,.;:\/\\]/g, '')
      .toLowerCase();
  }

  function escapeHtml(text) {
    return String(text == null ? '' : text).replace(/[&<>"]/g, function (ch) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[ch];
    });
  }

  function invoke(cmd, args) {
    var internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      return Promise.reject(new Error('Tauri IPC 不可用'));
    }
    return internals.invoke(cmd, args);
  }

  function hiddenByAncestor(el) {
    // A hidden ancestor hides everything below it (a page keeps its 「下一题」
    // button in the DOM but hidden on the last question).
    for (var node = el; node && node.nodeType === 1; node = node.parentElement) {
      var style = window.getComputedStyle(node);
      if (style.display === 'none' || style.visibility === 'hidden') return true;
    }
    return false;
  }

  function isVisible(el) {
    if (!el || !el.isConnected) return false;
    if (hiddenByAncestor(el)) return false;
    var rect = el.getBoundingClientRect();
    if (rect.width < 1 || rect.height < 1) return false;
    return window.getComputedStyle(el).opacity !== '0';
  }

  // ---- overlay -----------------------------------------------------------

  var overlay = null;
  var statusNode = null;
  var logNode = null;
  var startButton = null;
  var tolerantButton = null;
  var stopButton = null;
  var unresolvedNode = null;

  function ensureOverlay() {
    if (overlay && overlay.isConnected) return;
    overlay = document.createElement('div');
    overlay.id = '__zhs_attempt_overlay';
    overlay.setAttribute(
      'style',
      [
        'position:fixed',
        'right:18px',
        'bottom:18px',
        'z-index:2147483647',
        'width:380px',
        'max-height:76vh',
        'overflow:auto',
        'padding:12px 14px',
        'border-radius:12px',
        'background:#111827',
        'color:#f9fafb',
        'font:13px/1.5 "Microsoft YaHei",system-ui,sans-serif',
        'box-shadow:0 12px 32px rgba(0,0,0,.45)',
      ].join(';'),
    );
    overlay.innerHTML =
      '<div style="font-weight:700;margin-bottom:6px">知到 · 网页作答</div>' +
      '<div id="__zhs_a_status" style="opacity:.9;min-height:36px;white-space:pre-wrap">等待进入试卷页…</div>' +
      '<div id="__zhs_a_unresolved" style="display:none;margin:8px 0;padding:8px;border-radius:8px;background:#3f1d1d;font-size:12px;max-height:140px;overflow:auto"></div>' +
      '<div style="display:flex;flex-wrap:wrap;gap:8px;margin:10px 0">' +
      '<button id="__zhs_a_start" style="all:unset;cursor:pointer;padding:6px 12px;border-radius:8px;background:#2563eb;color:#fff;display:none">自动作答并提交</button>' +
      '<button id="__zhs_a_tolerant" style="all:unset;cursor:pointer;padding:6px 12px;border-radius:8px;background:#b91c1c;color:#fff;display:none">容错试做并提交（未解析题任选首项，会得低分）</button>' +
      '<button id="__zhs_a_stop" style="all:unset;cursor:pointer;padding:6px 12px;border-radius:8px;background:#374151;color:#fff">停止</button>' +
      '</div>' +
      '<div id="__zhs_a_log" style="opacity:.75;font-size:12px;max-height:180px;overflow:auto"></div>' +
      '<div style="opacity:.6;margin-top:8px">页面一次显示一题：开始后逐题匹配答案并点「下一题」，最后提交。若平台弹出滑块/安全验证，请先在窗口内手动完成，通过后自动继续。严格模式遇到没有答案的题会停下、不提交；容错试做会把这类题任选首项先提交本次，之后可再用「网页重做」提交。</div>';
    document.documentElement.appendChild(overlay);
    statusNode = overlay.querySelector('#__zhs_a_status');
    logNode = overlay.querySelector('#__zhs_a_log');
    startButton = overlay.querySelector('#__zhs_a_start');
    tolerantButton = overlay.querySelector('#__zhs_a_tolerant');
    stopButton = overlay.querySelector('#__zhs_a_stop');
    unresolvedNode = overlay.querySelector('#__zhs_a_unresolved');
    startButton.addEventListener('click', function () {
      startMode('strict');
    });
    tolerantButton.addEventListener('click', function () {
      startMode('tolerant');
    });
    stopButton.addEventListener('click', function () {
      A.stopped = true;
      setStatus('已请求停止…');
    });
  }

  function setStatus(text) {
    if (statusNode) statusNode.textContent = text;
  }

  function log(text) {
    if (!logNode) return;
    var line = document.createElement('div');
    line.textContent = text;
    logNode.appendChild(line);
    while (logNode.childElementCount > 120) logNode.firstElementChild.remove();
    logNode.scrollTop = logNode.scrollHeight;
  }

  /**
   * Progress line that also reaches the app's exam log file, so a run can be
   * diagnosed without the window. Never pass answer text.
   */
  function trace(text) {
    log(text);
    invoke('zhs_exam_js_error', {
      windowLabel: CTX.windowLabel || 'zhs-exam',
      message: '[attempt] ' + text,
    }).catch(function () {});
  }

  /** What the page looks like where questions should be (no page text). */
  function domSummary() {
    var counts = QUESTION_SELECTORS.map(function (selector) {
      return selector + '×' + document.querySelectorAll(selector).length;
    });
    var classes = {};
    Array.prototype.forEach.call(document.querySelectorAll('[class]'), function (el) {
      String(el.getAttribute('class') || '')
        .split(/\s+/)
        .forEach(function (name) {
          if (/question|option|topic|subject|answer|choice|exam|radio|check/i.test(name)) {
            classes[name] = (classes[name] || 0) + 1;
          }
        });
    });
    var top = Object.keys(classes)
      .sort(function (a, b) {
        return classes[b] - classes[a];
      })
      .slice(0, 45)
      .map(function (name) {
        return name + '×' + classes[name];
      });
    return (
      'readyState=' +
      document.readyState +
      ' selectors[' +
      counts.join(' ') +
      '] classes[' +
      top.join(' ') +
      '] inputs=' +
      document.querySelectorAll('input').length +
      ' iframes=' +
      document.querySelectorAll('iframe').length
    );
  }

  function hideLoadingPanel() {
    try {
      if (window.__ZHS_HIDE_LOADING__) window.__ZHS_HIDE_LOADING__();
    } catch (e) {
      /* ignore */
    }
  }

  function injectedCookieCount() {
    var count = Number(window.__ZHS_INJECTED_COUNT__ || 0);
    return Number.isFinite(count) ? count : 0;
  }

  function profileLabel() {
    if (window.__ZHS_PROFILE_PERSISTENT__) {
      return '持久考试配置（首次需在窗口内登录一次）';
    }
    if (window.__ZHS_PROFILE_SHARED__) {
      return '共享登录配置（无需注入 Cookie）';
    }
    return '已注入 Cookie ' + injectedCookieCount() + ' 条';
  }

  /** SPA crashed / no paper: show the diagnostic panel with the last log lines. */
  function showCrashPanel(reason) {
    var recent = '';
    if (logNode) {
      recent = Array.from(logNode.children)
        .slice(-20)
        .map(function (node) {
          return node.textContent || '';
        })
        .join('\n');
    }
    var detail =
      reason +
      '\n\n目标地址：' +
      String(location.href) +
      '\n' +
      profileLabel() +
      '；最近日志：\n' +
      (recent || '（暂无）');
    try {
      if (window.__ZHS_SHOW_ERROR__) window.__ZHS_SHOW_ERROR__('未能读取试卷', detail);
    } catch (e) {
      setStatus('未能读取试卷：' + reason);
    }
  }

  // ---- DOM helpers -------------------------------------------------------

  /**
   * Question containers, most specific first. The platform's answer page
   * renders every question as an `.examPaper_subject` inside a wrapper that
   * is hidden (`display: none`) unless the question is the current one, so
   * only the question on screen is visible at any time.
   */
  var QUESTION_SELECTORS = [
    '.examPaper_subject',
    '[class*="question-item" i]',
    '[class*="questionItem" i]',
    '.question',
    '[class*="exam-question" i]',
    '[class*="que-item" i]',
  ];
  var OPTION_SELECTORS = [
    '[class*="option" i]',
    '[class*="Option" i]',
    '[role="radio"]',
    '[role="checkbox"]',
    'label',
    'li',
  ];
  var QID_ATTRS = [
    'data-question-id',
    'data-questionid',
    'data-question',
    'data-qid',
    'data-id',
    'questionid',
    'qid',
  ];

  /** The checkbox/radio that carries an option row's selection (it is hidden
   * by the page; the row itself is what the user clicks). */
  function optionInput(row) {
    return row && row.querySelector
      ? row.querySelector('input[type="checkbox"],input[type="radio"]')
      : null;
  }

  function optionNodes(container) {
    // The platform's layout: `.subject_node` (one per question) holds one
    // `.nodeLab` per option.
    var rows = Array.prototype.filter.call(
      container.querySelectorAll('.nodeLab'),
      function (row) {
        return isVisible(row) && !!optionInput(row);
      },
    );
    if (rows.length > 0) return rows;
    var nodes = [];
    for (var i = 0; i < OPTION_SELECTORS.length; i += 1) {
      var found = Array.from(container.querySelectorAll(OPTION_SELECTORS[i]));
      for (var j = 0; j < found.length; j += 1) {
        var node = found[j];
        if (!isVisible(node)) continue;
        if (nodes.indexOf(node) >= 0) continue;
        // Skip wrappers that contain another candidate (keep the innermost).
        var text = clean(node.innerText || node.textContent);
        if (!text || text.length > 500) continue;
        nodes.push(node);
      }
    }
    return nodes;
  }

  /** Option text without the letter label ("A."). */
  function optionContent(row) {
    if (!row.querySelector) return clean(row.innerText || row.textContent);
    var clone = row.cloneNode(true);
    Array.prototype.forEach.call(clone.querySelectorAll('.mr10'), function (label) {
      label.remove();
    });
    var text = clean(clone.innerText || clone.textContent);
    return text.replace(/^\s*[A-Ha-h]\s*[.、．,，:：]\s*/, '');
  }

  function questionNodes() {
    var candidates = [];
    for (var i = 0; i < QUESTION_SELECTORS.length; i += 1) {
      Array.prototype.forEach.call(
        document.querySelectorAll(QUESTION_SELECTORS[i]),
        function (node) {
          if (isVisible(node) && candidates.indexOf(node) < 0) candidates.push(node);
        },
      );
    }
    var platform = candidates.filter(function (node) {
      return node.classList.contains('examPaper_subject');
    });
    if (platform.length > 0) candidates = platform;
    // A candidate that merely wraps another one is not a question itself.
    candidates = candidates.filter(function (node) {
      return !candidates.some(function (other) {
        return other !== node && node.contains(other);
      });
    });
    // Keep nodes that look like one question: at least two options and a
    // non-trivial stem.
    return candidates.filter(function (node) {
      var text = clean(node.innerText || node.textContent);
      return optionNodes(node).length >= 2 && text.length >= 6;
    });
  }

  function questionIdOf(node, index) {
    // The platform anchors the question number with its id: `anchor_<id>`.
    var anchor = node.querySelector ? node.querySelector('[id^="anchor_"]') : null;
    if (anchor) {
      var anchorId = String(anchor.id || '').slice('anchor_'.length);
      if (/^[A-Za-z0-9_-]{3,}$/.test(anchorId)) return anchorId;
    }
    var el = node;
    for (var depth = 0; depth < 6 && el; depth += 1, el = el.parentElement) {
      for (var i = 0; i < QID_ATTRS.length; i += 1) {
        var value = el.getAttribute && el.getAttribute(QID_ATTRS[i]);
        if (value && /^[A-Za-z0-9_-]{3,}$/.test(value)) return value;
      }
    }
    var html = node.outerHTML || '';
    var match = html.match(/(?:questionId|questionid|qid)["']?\s*[:=]\s*["']?([A-Za-z0-9_-]{3,})/);
    return match ? match[1] : 'dom-q-' + index;
  }

  function stemOf(node, options) {
    // The platform keeps the stem in `.subject_describe`, apart from the
    // options and from the type/score line.
    var platformStem = node.querySelector
      ? node.querySelector('.subject_stem .subject_describe')
      : null;
    if (platformStem) {
      var stemText = clean(platformStem.innerText || platformStem.textContent);
      if (stemText) return stemText;
    }
    var clone = node.cloneNode(true);
    // Remove option texts so the stem does not contain answer options.
    var removedSelectors = OPTION_SELECTORS.join(',');
    Array.from(clone.querySelectorAll(removedSelectors)).forEach(function (item) {
      item.remove();
    });
    var text = clean(clone.innerText || clone.textContent);
    if (text) return text;
    // Fallback: full text with option contents stripped.
    var full = clean(node.innerText || node.textContent);
    options.forEach(function (option) {
      if (option.content && full.indexOf(option.content) >= 0) {
        full = full.replace(option.content, ' ');
      }
    });
    return clean(full);
  }

  function kindNameOf(node) {
    var type = node.querySelector ? node.querySelector('.subject_type') : null;
    var text = clean(
      type ? type.innerText || type.textContent : node.innerText || node.textContent,
    );
    if (/多选/.test(text)) return '多选题';
    if (/判断/.test(text)) return '判断题';
    if (/填空/.test(text)) return '填空题';
    return '单选题';
  }

  function readQuestions() {
    var nodes = questionNodes();
    var questions = [];
    for (var i = 0; i < nodes.length; i += 1) {
      var node = nodes[i];
      var options = optionNodes(node).map(function (row, index) {
        var input = optionInput(row);
        var id =
          (input && input.value ? String(input.value) : '') ||
          row.getAttribute('data-option-id') ||
          row.getAttribute('data-id') ||
          null;
        return { id: id, content: optionContent(row), el: row, index: index };
      });
      // Drop duplicate option rows that contain the same text.
      var seen = {};
      options = options.filter(function (option) {
        var key = norm(option.content);
        if (!key || seen[key]) return false;
        seen[key] = true;
        return true;
      });
      if (options.length < 2) continue;
      questions.push({
        questionId: questionIdOf(node, i),
        stem: stemOf(node, options),
        kindName: kindNameOf(node),
        score: 0,
        options: options,
        node: node,
      });
    }
    return questions;
  }

  function pageText() {
    return clean(
      document.body ? document.body.innerText || document.body.textContent : '',
    );
  }

  /** 1-based number of the question on screen (`.subject_num`), else 0. */
  function questionNumber() {
    // Every question stays in the DOM (hidden unless it is the current one),
    // so the first `.subject_num` is always question 1: read the visible one.
    var nodes = document.querySelectorAll('.examPaper_subject .subject_num');
    for (var i = 0; i < nodes.length; i += 1) {
      if (hiddenByAncestor(nodes[i])) continue;
      var text = clean(nodes[i].innerText || nodes[i].textContent);
      return /^\d+$/.test(text) ? Number(text) : 0;
    }
    return 0;
  }

  /** How many questions the page says the paper has, else 0. */
  function questionTotal() {
    var match = pageText().match(/总题数[:：]\s*(\d+)/);
    return match ? Number(match[1]) : 0;
  }

  function errorText(error) {
    return error && error.message ? error.message : String(error);
  }

  function textNodesMatching(regexp, limit) {
    var nodes = Array.from(document.querySelectorAll('button,a,div,span,li,label'));
    var out = [];
    for (var i = 0; i < nodes.length; i += 1) {
      var node = nodes[i];
      if (!isVisible(node)) continue;
      var text = clean(node.innerText || node.textContent);
      if (!text || text.length > 18 || !regexp.test(text)) continue;
      var childSame = Array.from(node.children).some(function (child) {
        return clean(child.innerText || child.textContent) === text;
      });
      if (childSame) continue;
      out.push(node);
      if (limit && out.length >= limit) break;
    }
    return out;
  }

  function findNextButton() {
    var buttons = textNodesMatching(/^(下一题|保存并下一题|下一题\/保存|保存并继续|下一题并保存)$/, 4);
    if (buttons.length > 0) return buttons[0];
    return null;
  }

  function findSubmitButton() {
    var buttons = textNodesMatching(/^(提交作业|提交试卷|交卷|提交)$/, 4);
    if (buttons.length > 0) return buttons[0];
    return null;
  }

  function clickNode(node) {
    try {
      node.scrollIntoView({ block: 'center' });
      node.click();
      return true;
    } catch (e) {
      return false;
    }
  }

  function rowIsSelected(row) {
    var input = optionInput(row);
    return !!(input && input.checked);
  }

  /**
   * Bring one option to `wanted` and only believe it once the page shows it.
   * The row carries the platform's own click handler; single-choice and judge
   * rows ignore a click that comes within 3 s of the previous one, so a click
   * that does not take is tried again after that limit.
   */
  async function setOption(row, wanted) {
    for (var attempt = 0; attempt < 4; attempt += 1) {
      if (rowIsSelected(row) === wanted) return true;
      await waitForCaptcha('作答');
      if (A.stopped) return false;
      // First the row itself (what a user clicks), then its native control.
      var input = optionInput(row);
      if (!clickNode(attempt === 0 || !input ? row : input)) return false;
      for (var waited = 0; waited < 1500; waited += 100) {
        await sleep(100);
        if (rowIsSelected(row) === wanted) return true;
      }
      await sleep(3100);
    }
    return rowIsSelected(row) === wanted;
  }

  var YES_WORDS = /^(对|正确|√|是|t|true|y|yes)$/;
  var NO_WORDS = /^(错|错误|×|否|f|false|n|no)$/;

  /** Judge options are written 对/错, 正确/错误, √/× … */
  function judgeSide(text) {
    var word = norm(text).replace(/[.。]/g, '');
    if (YES_WORDS.test(word)) return 'yes';
    if (NO_WORDS.test(word)) return 'no';
    return '';
  }

  function stripLetter(text) {
    return clean(text).replace(/^[A-Ha-h]\s*[.、．,，:：]\s*/, '');
  }

  /** The option whose text is `content` (an answer from the bank). */
  function matchOption(question, content) {
    var target = norm(stripLetter(content));
    if (!target) return null;
    var judge = /判断/.test(question.kindName) ? judgeSide(target) : '';
    for (var i = 0; i < question.options.length; i += 1) {
      var option = question.options[i];
      var text = norm(option.content);
      if (!text) continue;
      if (text === target) return option;
      if (judge && judgeSide(text) === judge) return option;
      // The bank and the page may differ by markup or a truncated tail.
      if (
        target.length >= 2 &&
        text.length >= 2 &&
        (text.indexOf(target) >= 0 || target.indexOf(text) >= 0)
      ) {
        return option;
      }
    }
    return null;
  }

  /**
   * Make the question's selection exactly `answers` (option contents from the
   * bank) and report what could not be done. With `keepExtra`, options that
   * are already selected but are not in `answers` are left alone.
   */
  async function applyAnswers(question, answers, keepExtra) {
    var wanted = {};
    var missing = [];
    (answers || []).forEach(function (answer) {
      var option = matchOption(question, answer);
      if (option) wanted[option.index] = true;
      else missing.push(answer);
    });
    var failed = null;
    // Choose first, then undo: on a single-choice or judge question the page
    // clears the other rows by itself once one is chosen, so a radio row is
    // never clicked to deselect it (that click would select it).
    for (var pass = 0; pass < 2 && !failed; pass += 1) {
      for (var i = 0; i < question.options.length; i += 1) {
        var option = question.options[i];
        var should = !!wanted[option.index];
        if (should !== (pass === 0)) continue;
        var input = optionInput(option.el);
        if (!should && input && input.type === 'radio') continue;
        if (!should && keepExtra && rowIsSelected(option.el)) continue;
        if (rowIsSelected(option.el) === should) continue;
        if (!(await setOption(option.el, should))) {
          failed = option;
          break;
        }
      }
    }
    return { missing: missing, failed: failed };
  }

  /** Whether the visible questions are no longer exactly those in `before`. */
  function questionsMoved(before) {
    var now = readQuestions().map(function (question) {
      return question.questionId;
    });
    if (now.length !== before.length) return true;
    return now.some(function (id, i) {
      return id !== before[i];
    });
  }

  /**
   * Wait for 「下一题」 to take effect. The page saves the answer first and
   * only moves on when the save succeeded; a captcha raised by the save is
   * completed by the user, after which the page resends by itself.
   */
  async function waitForQuestionChange(before) {
    var deadline = Date.now() + 40000;
    while (Date.now() < deadline) {
      await sleep(500);
      if (A.stopped) return false;
      if (captchaVisible()) {
        await waitForCaptcha('作答');
        deadline = Date.now() + 40000;
        continue;
      }
      if (questionsMoved(before)) {
        // A re-render can leave no question for a moment: require it to hold.
        await sleep(400);
        return A.stopped ? false : questionsMoved(before);
      }
    }
    return false;
  }

  // ---- captcha -----------------------------------------------------------

  /**
   * Captcha widgets the platform serves (NetEase 易盾 and Tencent 防水墙).
   * Both SDKs keep their markup in the page while hidden, so only a widget
   * that is actually rendered counts. Never decide this from page text: the
   * paper's own instructions mention verification too.
   */
  var CAPTCHA_SELECTORS = [
    '.yidun_popup',
    '.yidun_modal',
    '.yidun--popup',
    'iframe[src*="captcha.gtimg.com"]',
    '[id^="tcaptcha_popup"]',
    '[class*="tcaptcha-popup"]',
    '[class*="tcaptcha_popup"]',
  ];

  function rendered(el) {
    for (
      var node = el;
      node && node.nodeType === 1;
      node = node.parentElement
    ) {
      var style = window.getComputedStyle(node);
      if (
        style.display === 'none' ||
        style.visibility === 'hidden' ||
        style.opacity === '0'
      ) {
        return false;
      }
    }
    var rect = el.getBoundingClientRect();
    var onScreen =
      rect.width >= 60 &&
      rect.height >= 60 &&
      rect.right > 0 &&
      rect.bottom > 0 &&
      rect.left < window.innerWidth &&
      rect.top < window.innerHeight;
    if (!onScreen) return false;
    // A captcha is a modal: nothing may cover its middle. A widget that is
    // merely preloaded behind the page does not count.
    var top = document.elementFromPoint(
      rect.left + rect.width / 2,
      rect.top + rect.height / 2,
    );
    return top === el || (!!top && el.contains(top));
  }

  function captchaVisible() {
    for (var i = 0; i < CAPTCHA_SELECTORS.length; i += 1) {
      var nodes = document.querySelectorAll(CAPTCHA_SELECTORS[i]);
      for (var j = 0; j < nodes.length; j += 1) {
        if (rendered(nodes[j])) return true;
      }
    }
    return false;
  }

  /**
   * Pause while a captcha widget is on screen. The app has no solver for it
   * (the backend hook is a stub), so the user completes it by hand and the
   * flow continues once the widget is gone. We never click random coordinates.
   */
  async function waitForCaptcha(resume) {
    if (!captchaVisible()) return;
    setStatus(
      '平台要求安全验证（滑块）：请在窗口内完成；通过后会自动继续' +
        resume +
        '。',
    );
    trace('captcha is up; waiting for the user');
    try {
      await invoke('zhs_exam_solve_captcha', {
        windowLabel: CTX.windowLabel || '',
        pngBase64: '',
      });
      log('验证码已自动处理');
    } catch (error) {
      log('应用无法自动完成验证码，等待手动完成');
    }
    var deadline = Date.now() + 15 * 60 * 1000;
    while (captchaVisible() && Date.now() < deadline) {
      if (A.stopped) return;
      await sleep(1500);
    }
    if (A.stopped) return;
    if (captchaVisible()) {
      log('等待安全验证超时');
      return;
    }
    trace('captcha passed; continuing');
    await sleep(1500);
  }

  // ---- plan --------------------------------------------------------------

  /** The question as the app's plan command expects it. */
  function toDto(question) {
    return {
      questionId: question.questionId,
      stem: question.stem,
      kindName: question.kindName,
      options: question.options.map(function (option) {
        return { id: option.id, content: option.content };
      }),
    };
  }

  async function loadPlan() {
    if (A.planned || A.running) return;
    ensureOverlay();
    hideLoadingPanel();
    setStatus('等待试卷加载…');
    trace('waiting for the paper (' + profileLabel() + ')');
    var deadline = Date.now() + 180000;
    var questions = [];
    var polls = 0;
    while (Date.now() < deadline) {
      if (A.stopped) return;
      if (captchaVisible()) {
        // A captcha gates the paper: wait for the user, then start the 180 s
        // wait for the questions over.
        trace('a captcha gates the paper; waiting for the user');
        await waitForCaptcha('读取试卷');
        deadline = Date.now() + 180000;
        continue;
      }
      questions = readQuestions();
      if (questions.length > 0) break;
      polls += 1;
      // Ten seconds without a question: record what the page looks like, so a
      // layout change can be diagnosed from the exam log.
      if (polls === 5) trace('no question found after 10 s; ' + domSummary());
      await sleep(2000);
    }
    if (questions.length === 0) {
      setStatus(
        '未能读取到题目：请确认窗口里已经能看到题目（试卷页），然后刷新本窗口。',
      );
      trace('gave up: no question within 180 s');
      showCrashPanel('页面已加载，但 180 秒内没有读到任何题目（可能是 SPA 崩溃、会话失效或页面结构变化）。');
      return;
    }
    trace('read ' + questions.length + ' questions');
    A.questions = questions;
    // The page shows one question at a time: plan for the one on screen now.
    // The others are matched as the answering loop pages through them.
    var shown = questions[0];
    var number = questionNumber() || 1;
    setStatus('正在为第 ' + number + ' 题匹配答案…');
    try {
      var plan = await invoke('zhs_exam_webview_plan', {
        recruitId: CTX.recruitId,
        courseId: CTX.courseId,
        examId: CTX.examId,
        questions: questions.map(toDto),
      });
      A.plan = plan;
      A.planned = true;
      questions.forEach(function (question) {
        A.plannedIds[question.questionId] = true;
      });
      trace(
        'plan for the first question: resolved ' +
          plan.resolved +
          ' of ' +
          plan.total +
          (plan.complete ? ', complete' : ', incomplete') +
          '; the bank covers ' +
          (plan.paperResolved || 0) +
          ' of ' +
          (plan.paperTotal || 0) +
          ' questions of the paper' +
          (plan.aiEnabled ? '; the model answers the rest' : ''),
      );
      if (unresolvedNode) {
        var unresolved = plan.unresolved || [];
        if (unresolved.length) {
          unresolvedNode.style.display = 'block';
          unresolvedNode.innerHTML =
            (plan.aiEnabled
              ? '答案库和大模型都没有明确答案的题'
              : '答案库里没有答案的题') +
            '（容错试做会任选首项，会得低分）：<br>' +
            unresolved
              .slice(0, 20)
              .map(function (item) {
                return '· ' + escapeHtml(item.stem || item.questionId);
              })
              .join('<br>');
        } else {
          unresolvedNode.style.display = 'none';
          unresolvedNode.innerHTML = '';
        }
      }
      updatePlanButtons();
      // Say up front how much of the whole paper the bank covers: only the
      // first question is on screen, the run meets the others one by one.
      var total = questionTotal() || plan.paperTotal || 0;
      var coverage = '';
      if (plan.paperTotal > 0 && plan.paperResolved >= plan.paperTotal) {
        coverage = total > 1 ? '本试卷共 ' + total + ' 题，答案库全部能答。' : '';
      } else if (plan.paperTotal > 0) {
        coverage = plan.aiEnabled
          ? '本试卷共 ' +
            total +
            ' 题：答案库能答 ' +
            plan.paperResolved +
            ' 题，其余的题交给大模型分析作答。'
          : '本试卷共 ' +
            total +
            ' 题，答案库能答 ' +
            plan.paperResolved +
            ' 题：严格作答会在第一道没有答案的题前停下（不提交），到时可点红色「容错试做」继续。';
      } else if (total) {
        coverage = '本试卷共 ' + total + ' 题。';
      }
      if (plan.complete && answeredByModel(plan, shown.questionId)) {
        setStatus(
          '第 ' +
            number +
            ' 题由大模型分析作答（可能出错）。' +
            '答案库里没有答案的题都会这样处理，给不出明确答案的题会停下、不提交。' +
            coverage +
            '点击「自动作答并提交」后逐题作答并提交。',
        );
        log('第 ' + number + ' 题由大模型分析作答。');
      } else if (plan.complete) {
        setStatus(
          '第 ' +
            number +
            ' 题已匹配到答案。' +
            (plan.aiEnabled ? '答案库里没有答案的题会交给大模型分析作答（可能出错）。' : '') +
            coverage +
            '点击「自动作答并提交」后逐题作答并提交。',
        );
        log('第 ' + number + ' 题命中答案库，可严格自动作答。');
      } else {
        setStatus(
          '第 ' +
            number +
            ' 题' +
            (plan.aiEnabled ? '答案库和大模型都没有给出明确答案' : '在答案库里没有答案') +
            '，严格模式不可用。' +
            coverage +
            '可点红色「容错试做」：没有答案的题任选首项（会得低分）。' +
            (plan.aiEnabled
              ? ''
              : '\n想按分析作答：到主界面「作业/考试」右上角的「大模型分析」里配置并开启大模型。'),
        );
        log(
          '未解析题目 id：' +
            (plan.unresolved || [])
              .map(function (item) {
                return item.questionId;
              })
              .join(', '),
        );
      }
    } catch (error) {
      setStatus(
        '读取答题计划失败：' +
          errorText(error) +
          '\n可点红色「容错试做」，或手动完成后自行提交。',
      );
      trace('plan failed: ' + errorText(error));
      // The tolerant run does not need the plan; keep it reachable.
      A.plan = {
        complete: false,
        resolved: 0,
        total: 0,
        answers: {},
        unresolved: [],
        paperTotal: 0,
        paperResolved: 0,
        aiAnswered: [],
        aiEnabled: false,
      };
      A.planned = true;
      updatePlanButtons();
    }
  }

  function readScoreFromPage() {
    // Only the score report counts: the header's 「成绩类型」 line is far
    // from a number, so it does not match.
    var match = pageText().match(/(?:得分|成绩|分数)[^0-9]{0,4}(\d{1,3}(?:\.\d+)?)/);
    if (match) return Number(match[1]);
    return null;
  }

  /** Whether the app answers questions the bank cannot with a model. */
  function modelEnabled() {
    return !!(A.plan && A.plan.aiEnabled);
  }

  function answeredByModel(plan, questionId) {
    return (plan.aiAnswered || []).indexOf(questionId) >= 0;
  }

  function updatePlanButtons() {
    if (!A.plan || !startButton || !tolerantButton) return;
    if (A.running) {
      startButton.style.display = 'none';
      tolerantButton.style.display = 'none';
      return;
    }
    var complete = A.plan.complete && !A.strictBlocked;
    startButton.style.display = complete ? 'inline-block' : 'none';
    tolerantButton.style.display = complete ? 'none' : 'inline-block';
  }

  /**
   * In-page confirm box: resolves `true` only when the user clicks the
   * confirming button. `window.confirm` cannot be used here: the dialog
   * plugin replaces it with an async function in every window, the exam
   * window is not allowed to make that call, so it rejects — and the promise
   * it returns is truthy, so a run would start without anyone confirming
   * (seen live on 2026-11-28).
   */
  function askUser(text, okLabel) {
    return new Promise(function (resolve) {
      var backdrop = document.createElement('div');
      backdrop.id = '__zhs_confirm';
      backdrop.setAttribute(
        'style',
        'position:fixed;inset:0;z-index:2147483646;background:rgba(15,23,42,.55);display:flex;align-items:center;justify-content:center',
      );
      var box = document.createElement('div');
      box.setAttribute(
        'style',
        'width:460px;max-width:92vw;max-height:80vh;overflow:auto;background:#fff;color:#0f172a;border-radius:12px;padding:22px 24px;font:14px/1.8 "Microsoft YaHei",system-ui,sans-serif;box-shadow:0 18px 50px rgba(0,0,0,.35)',
      );
      var message = document.createElement('div');
      message.style.whiteSpace = 'pre-wrap';
      message.textContent = text;
      var buttons = document.createElement('div');
      buttons.style.cssText =
        'display:flex;gap:10px;justify-content:flex-end;margin-top:18px';
      var cancel = document.createElement('button');
      cancel.type = 'button';
      cancel.textContent = '取消';
      cancel.className = '__zhs_confirm_cancel';
      cancel.style.cssText =
        'all:unset;cursor:pointer;padding:8px 18px;border-radius:8px;background:#e5e7eb;color:#0f172a';
      var ok = document.createElement('button');
      ok.type = 'button';
      ok.textContent = okLabel;
      ok.className = '__zhs_confirm_ok';
      ok.style.cssText =
        'all:unset;cursor:pointer;padding:8px 18px;border-radius:8px;background:#dc2626;color:#fff';
      buttons.appendChild(cancel);
      buttons.appendChild(ok);
      box.appendChild(message);
      box.appendChild(buttons);
      backdrop.appendChild(box);
      (document.body || document.documentElement).appendChild(backdrop);
      var finished = false;
      function finish(value) {
        if (finished) return;
        finished = true;
        document.removeEventListener('keydown', onKey, true);
        if (backdrop.isConnected) backdrop.remove();
        resolve(value);
      }
      function onKey(event) {
        if (event.key === 'Escape') finish(false);
      }
      cancel.onclick = function () {
        finish(false);
      };
      ok.onclick = function () {
        finish(true);
      };
      document.addEventListener('keydown', onKey, true);
      // 「取消」 keeps the focus, so a stray Enter never starts a run.
      try {
        cancel.focus();
      } catch (e) {
        /* ignore */
      }
    });
  }

  async function startMode(mode) {
    if (A.running || !A.plan) return;
    if (mode === 'strict' && (!A.plan.complete || A.strictBlocked)) return;
    if (mode === 'strict' && modelEnabled()) {
      // The page shows one question at a time, so how many of the others the
      // bank covers is only known while the run goes: say what happens to
      // the rest before anything is submitted.
      var confirmed = await askUser(
        '答案库里没有答案的题，会交给大模型分析作答（题目和选项会发送给你配置的接口）。\n' +
          '大模型也可能答错；它给不出明确答案的题会停下、不提交。\n\n' +
          '全部答完后会真实提交。确认开始？',
        '开始作答',
      );
      if (!confirmed || A.running) return;
    }
    if (mode === 'tolerant') {
      var ok = await askUser(
        '容错试做会把答案库里没有的题任选首项（多选只选一项），这些题会得低分。\n' +
          '从窗口里当前显示的题目开始作答，全部答完后提交；之后可在「已提交」里点「网页重做」重新提交。\n\n' +
          '本次会真实提交并可能消耗一次尝试机会。确认开始？',
        '开始容错试做',
      );
      if (!ok || A.running) return;
    }
    void runAnswering(mode);
  }

  /** Answer-bank answers for the question on screen, via the app. */
  async function planAnswers(question) {
    if (A.plan && A.plannedIds[question.questionId]) {
      return (A.plan.answers[question.questionId] || []).slice();
    }
    var plan = await invoke('zhs_exam_webview_plan', {
      recruitId: CTX.recruitId,
      courseId: CTX.courseId,
      examId: CTX.examId,
      questions: [toDto(question)],
    });
    var found = plan.answers[question.questionId] || [];
    trace(
      'plan for question ' +
        (questionNumber() || '?') +
        ': ' +
        (found.length
          ? answeredByModel(plan, question.questionId)
            ? 'answered by the model'
            : 'resolved'
          : 'no answer'),
    );
    return found.slice();
  }

  function stopRun(message) {
    setStatus(message);
    A.running = false;
    updatePlanButtons();
  }

  /** The count in the platform's 「您还有 N 道题未作答,是否确认提交?」 dialog. */
  function pendingUnanswered() {
    var match = pageText().match(/您还有\s*(\d+)\s*道题未作答/);
    return match ? Number(match[1]) : null;
  }

  /**
   * Answer the paper one screen at a time. The platform shows a single
   * question and saves it when 「下一题」 is clicked; every question is
   * matched against the answer bank as it comes up. A layout that shows
   * several questions at once goes through the same loop.
   */
  async function runAnswering(mode) {
    if (A.running) return;
    A.running = true;
    A.stopped = false;
    ensureOverlay();
    updatePlanButtons();
    var tolerant = mode === 'tolerant';
    var done = {};
    var fallbackCount = 0;
    var lastNumber = questionNumber();
    setStatus(tolerant ? '开始容错试做：没有答案的题将任选首项…' : '开始自动作答…');
    trace('answering started (' + mode + ')');

    for (var screens = 0; screens < 300; screens += 1) {
      // Saving an answer can raise the platform's captcha; let the user clear
      // it before touching the next question.
      await waitForCaptcha('作答');
      if (A.stopped) {
        stopRun('已停止：未提交。请手动检查并决定是否继续。');
        return;
      }
      var visible = readQuestions();
      if (!visible.length) {
        stopRun('没有读到当前题目，已停止且未提交；请手动完成。');
        return;
      }
      var before = visible.map(function (question) {
        return question.questionId;
      });

      for (var v = 0; v < visible.length; v += 1) {
        var question = visible[v];
        if (done[question.questionId]) continue;
        var number = questionNumber() || lastNumber + 1;
        lastNumber = number;

        var answers = [];
        try {
          setStatus('正在为第 ' + number + ' 题匹配答案…');
          answers = await planAnswers(question);
        } catch (error) {
          if (!tolerant) {
            A.strictBlocked = true;
            stopRun(
              '读取第 ' +
                number +
                ' 题的答题计划失败：' +
                errorText(error) +
                '\n已停止且未提交；可点红色「容错试做」从本题继续，或手动完成后自行提交。',
            );
            return;
          }
          trace('plan failed for question ' + number + '; the tolerant run goes on');
        }
        if (A.stopped) {
          stopRun('已停止：未提交。请手动检查并决定是否继续。');
          return;
        }
        // Re-read the live DOM in case the page re-rendered.
        var live = readQuestions().filter(function (item) {
          return item.questionId === question.questionId;
        })[0];
        if (live) question = live;

        // Tolerant mode: a question the bank cannot answer gets its first
        // option (exactly one, multi-select included).
        var fallback = !answers.length;
        if (fallback && !tolerant) {
          A.strictBlocked = true;
          stopRun(
            '第 ' +
              number +
              ' 题' +
                (modelEnabled() ? '答案库和大模型都没有给出明确答案' : '在答案库里没有答案') +
                '，已暂停：未提交，前面题目的答案已保存。\n可点红色「容错试做」从本题继续（没有答案的题任选首项，会得低分），或手动完成后自行提交。',
          );
          return;
        }
        if (fallback && !question.options.length) {
          stopRun('第 ' + number + ' 题在页面中找不到选项，已停止且未提交。');
          return;
        }
        if (fallback) fallbackCount += 1;

        setStatus(
          (fallback ? '容错作答 ' : '作答 ') + number + '：' + question.stem.slice(0, 30),
        );
        var applied = await applyAnswers(
          question,
          fallback ? [question.options[0].content] : answers,
          fallback,
        );
        if (applied.failed) {
          // The page would not take one of the clicks.
          if (!tolerant) {
            A.strictBlocked = true;
            stopRun(
              '第 ' +
                number +
                ' 题有选项点了没有选中，已暂停：未提交，前面题目的答案已保存。\n可点红色「容错试做」从本题继续，或手动完成后自行提交。',
            );
            return;
          }
          trace('question ' + number + ': an option could not be set; going on');
        } else if (applied.missing.length && !fallback) {
          // Bank answers that match no option on the page.
          var anySelected = question.options.some(function (option) {
            return rowIsSelected(option.el);
          });
          if (!tolerant) {
            A.strictBlocked = true;
            stopRun(
              '第 ' +
                number +
                ' 题答案库里有 ' +
                applied.missing.length +
                ' 个答案和页面选项对不上，已暂停：未提交，前面题目的答案已保存。\n可点红色「容错试做」从本题继续，或手动完成后自行提交。',
            );
            return;
          }
          if (!anySelected && question.options.length) {
            await applyAnswers(question, [question.options[0].content], true);
            fallbackCount += 1;
          }
        }
        done[question.questionId] = true;
        trace(
          'question ' +
            number +
            ' answered' +
            (fallback ? ' (first option)' : '') +
            (applied.missing.length ? ' (' + applied.missing.length + ' bank answers unmatched)' : ''),
        );
        await sleep(rand(600, 1200));
        if (A.stopped) {
          stopRun('已停止：未提交。请手动检查并决定是否继续。');
          return;
        }
      }

      // The last question shows 「保存」 instead of 「下一题」, and a page that
      // lists every question has no 「下一题」 at all.
      var next = findNextButton();
      if (!next) break;
      clickNode(next);
      if (!(await waitForQuestionChange(before))) {
        stopRun(
          '点了「下一题」但 40 秒内页面没有翻页（答案可能没有保存成功），已停止且未提交。\n可手动点「下一题」，再点「自动作答并提交」从当前这道题继续。',
        );
        return;
      }
      await sleep(400);
    }

    // ---- submit ----------------------------------------------------------
    await waitForCaptcha('提交作业');
    if (A.stopped) {
      stopRun('已停止：未提交。');
      return;
    }
    trace('all questions answered; submitting');
    setStatus('全部题目已作答，正在点击「提交作业」…');
    await sleep(rand(800, 1500));
    var submit = findSubmitButton();
    if (!submit) {
      stopRun('找不到「提交作业」按钮，已停止且未提交；请手动检查后提交。');
      return;
    }
    clickNode(submit);
    trace('submit clicked; waiting for the platform');
    setStatus('已点击「提交作业」，正在等待平台处理…');
    var unanswered = null;
    for (var waited = 0; waited < 60000; waited += 1000) {
      await sleep(1000);
      if (A.stopped) break;
      // A save or the submit itself can raise the platform's captcha: the
      // page goes on by itself once the user passes it.
      if (captchaVisible()) {
        await waitForCaptcha('提交作业');
        continue;
      }
      unanswered = pendingUnanswered();
      if (unanswered !== null) break;
      if (readScoreFromPage() !== null) break;
    }
    if (unanswered !== null) {
      // Something on the paper is not answered (for example a question type
      // this script cannot do). Submitting anyway is the user's call.
      stopRun(
        '平台提示还有 ' +
          unanswered +
          ' 道题未作答，脚本没有替你点「确定」。请先点「取消」把剩下的题答完再提交；或确认无误后自己点「确定」。',
      );
      return;
    }
    trace(
      unanswered !== null
        ? 'submit stopped: ' + unanswered + ' questions unanswered, left for the user'
        : A.stopped
          ? 'submit wait interrupted'
          : 'submit wait ended; reading the result back',
    );
    setStatus('已提交，正在读取成绩与写入答案库…');
    var score = readScoreFromPage();
    try {
      var result = await invoke('zhs_exam_webview_submitted', {
        recruitId: CTX.recruitId,
        courseId: CTX.courseId,
        examId: CTX.examId,
        score: score,
      });
      trace(
        'submitted; bank updates ' +
          result.recorded_to_bank +
          ', below full marks ' +
          (result.wrongQuestions || []).length,
      );
      var scoreText =
        result.score === null || result.score === undefined
          ? '（成绩待刷新）'
          : '得分 ' + result.score + ' / ' + result.total_score;
      var wrong = result.wrongQuestions || [];
      var wrongText =
        wrong.length === 0
          ? '\n全部题目满分。'
          : '\n未得满分 ' +
            wrong.length +
            ' 题（不会自动重试）：\n' +
            wrong
              .slice(0, 8)
              .map(function (item) {
                return (
                  '· ' +
                  (item.stem || item.questionId).slice(0, 36) +
                  '（' +
                  item.score +
                  '/' +
                  item.fullScore +
                  '）'
                );
              })
              .join('\n') +
            (wrong.length > 8 ? '\n…' : '');
      wrong.slice(0, 20).forEach(function (item) {
        log('未满分：' + (item.stem || item.questionId).slice(0, 40));
      });
      if (tolerant) {
        setStatus(
          '容错试做已提交！' +
            scoreText +
            '（未解析 ' +
            fallbackCount +
            ' 题任选首项，会得低分）' +
            wrongText +
            '\n\n下一步：关闭本窗口 → 在作业列表「已提交」找到这场 → 点击「网页重做」并提交。',
        );
      } else {
        setStatus(
          '已提交！' +
            scoreText +
            '；写入答案库 ' +
            result.recorded_to_bank +
            ' 题。' +
            wrongText,
        );
      }
    } catch (error) {
      trace('reading the result back failed: ' + errorText(error));
      setStatus(
        '已提交，但回读成绩失败：' +
          errorText(error) +
          '。可关闭窗口后到「已提交」里查看。',
      );
    }
    A.running = false;
    updatePlanButtons();
  }

  /**
   * What the script reads right now, for diagnosing a layout from the exam
   * log. Option text is cut short; no answers are included.
   */
  A.inspect = function () {
    var containers = document.querySelectorAll('.examPaper_subject');
    return JSON.stringify({
      page: String(location.hash || '').slice(0, 60),
      containers: containers.length,
      visible: Array.prototype.filter.call(containers, isVisible).length,
      number: questionNumber(),
      questions: readQuestions().map(function (question) {
        return {
          id: question.questionId,
          kind: question.kindName,
          stem: question.stem.slice(0, 30),
          options: question.options.map(function (option) {
            return {
              id: option.id,
              text: option.content.slice(0, 30),
              selected: rowIsSelected(option.el),
            };
          }),
        };
      }),
    });
  };

  // ---- boot --------------------------------------------------------------

  function isLoginHost() {
    var host = String(location.hostname || '').toLowerCase();
    var href = String(location.href || '').toLowerCase();
    return (
      host.indexOf('login.') === 0 ||
      host.indexOf('passport.') === 0 ||
      host.indexOf('pass.') === 0 ||
      href.indexOf('/passport') >= 0 ||
      href.indexOf('login') >= 0
    );
  }

  function boot() {
    // Leave the platform login page completely alone: the Rust side shows the
    // one-time login banner and the user needs to click the QR/password widgets.
    if (isLoginHost()) {
      if (overlay && overlay.isConnected) overlay.remove();
      return;
    }
    ensureOverlay();
    if (!/dohomework/i.test(String(location.hash || ''))) {
      // `about:blank` while the Rust side injects cookies and navigates: keep
      // the loading panel up instead of showing a blank document.
      setStatus('正在加载考试页（Cookie 注入后自动跳转）…');
      setTimeout(boot, 2500);
      return;
    }
    hideLoadingPanel();
    setStatus(profileLabel() + '。已进入试卷页，正在读取题目…');
    trace('exam page entered (' + profileLabel() + ')');
    setTimeout(function () {
      void loadPlan();
    }, 3000);
  }

  if (document.readyState === 'loading') {
    window.addEventListener('load', function () {
      setTimeout(boot, 1500);
    });
  } else {
    setTimeout(boot, 1500);
  }
})();
