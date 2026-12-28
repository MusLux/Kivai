import { useEffect, useLayoutEffect, useRef, useState } from "react";

/**
 * 全局悬停提示。
 *
 * 为什么不用原生的 `title`：WebView2 里它不可靠——鼠标在小图标上稍微挪一下，
 * 或者元素被重画，那半秒的等待就重新计时，常常干脆等不出来（用户 2026-10-25
 * 报的「产出里的打开、在文件夹中显示，侧栏的删除会话，有时候不出提示」）。
 * 自己画就没这些毛病：进到元素上开始计时，期间怎么挪都不清零，离开才收起，
 * 延迟也比系统短，配色跟界面走。
 *
 * 用法：在任意元素上写 `data-tip="提示文字"`。去掉 `title` 之后图标按钮就没有
 * 名字了，所以图标按钮要另外补一个同文的 `aria-label`。整个应用只挂一个
 * `<TooltipLayer />`：事件挂在 document 上，不用逐个包组件。
 *
 * 默认画在元素下方；外层容器标了 `data-tip-pos="above"` 时优先画在上方。
 * 浏览器工具的内容区是原生子视图，永远盖在 HTML 上面，落在下方的提示会被
 * 网页挡掉——那里整块标记成 above，提示就画回工具栏/标题栏这一层。
 */

const SHOW_DELAY = 320;
const GAP = 6;
const MARGIN = 8;

type Tip = { text: string; x: number; y: number; above: boolean };

export function TooltipLayer() {
  const [tip, setTip] = useState<Tip | null>(null);
  const bubble = useRef<HTMLDivElement | null>(null);
  /** 当前鼠标停着的、带 `data-tip` 的元素（提示可能还在等延迟，也可能已经画出来了）。 */
  const anchor = useRef<HTMLElement | null>(null);
  const timer = useRef<ReturnType<typeof window.setTimeout> | null>(null);
  /** 鼠标左键按着的期间不弹：拖侧栏宽度、拖选文字时不应该一路冒出提示。 */
  const pressed = useRef(false);

  useEffect(() => {
    function hide() {
      if (timer.current !== null) {
        window.clearTimeout(timer.current);
        timer.current = null;
      }
      anchor.current = null;
      // 传 null 给已经是 null 的状态时 React 会跳过，不会白重画。
      setTip(null);
    }

    function show(el: HTMLElement) {
      const text = el.dataset.tip?.trim();
      if (!text || !el.isConnected) return;
      const r = el.getBoundingClientRect();
      // 收起来的元素（display:none）量出来是 0，别给它弹提示。
      if (r.width === 0 && r.height === 0) return;
      // 先按「下方居中」摆个大概；真实宽高要画出来才知道，useLayoutEffect 里校正。
      // 上方优先的偏好随这次提示一起存下来：换元素时不会串。
      setTip({
        text,
        x: r.left + r.width / 2,
        y: r.bottom + GAP,
        above: !!el.closest('[data-tip-pos="above"]'),
      });
    }

    function onOver(e: MouseEvent) {
      // 在窗口外松开时收不到 pointerup；靠按键状态兜底，别让提示从此不再出现。
      if (pressed.current && e.buttons === 0) pressed.current = false;
      const el =
        e.target instanceof Element
          ? e.target.closest<HTMLElement>("[data-tip]")
          : null;
      // 在同一个按钮内部挪动（按钮 → 里面的 SVG）会重复触发 mouseover。
      if (el === anchor.current) return;
      hide();
      if (!el || pressed.current) return;
      anchor.current = el;
      if (!el.dataset.tip?.trim()) return;
      timer.current = window.setTimeout(() => {
        timer.current = null;
        // 等延迟的这段时间里可能已经换到别的元素上了。
        if (anchor.current === el) show(el);
      }, SHOW_DELAY);
    }

    function onOut(e: MouseEvent) {
      const el = anchor.current;
      if (!el) return;
      // 从按钮移到它自己的子元素（SVG 路径）不算离开；
      // 移到别的 data-tip 元素上时这里照常收起，下一个 mouseover 会开新的。
      if (e.relatedTarget instanceof Node && el.contains(e.relatedTarget)) return;
      hide();
    }

    function onDown() {
      pressed.current = true;
      hide();
    }

    function onUp() {
      pressed.current = false;
    }

    function onBlur() {
      pressed.current = false;
      hide();
    }

    // 点下去、按键、滚动、窗口失焦：元素可能移位或消失，提示都不该继续挂着。
    document.addEventListener("mouseover", onOver);
    document.addEventListener("mouseout", onOut);
    document.addEventListener("pointerdown", onDown, true);
    document.addEventListener("pointerup", onUp, true);
    document.addEventListener("pointercancel", onUp, true);
    document.addEventListener("keydown", hide, true);
    window.addEventListener("scroll", hide, true);
    window.addEventListener("blur", onBlur);

    return () => {
      document.removeEventListener("mouseover", onOver);
      document.removeEventListener("mouseout", onOut);
      document.removeEventListener("pointerdown", onDown, true);
      document.removeEventListener("pointerup", onUp, true);
      document.removeEventListener("pointercancel", onUp, true);
      document.removeEventListener("keydown", hide, true);
      window.removeEventListener("scroll", hide, true);
      window.removeEventListener("blur", onBlur);
      if (timer.current !== null) window.clearTimeout(timer.current);
    };
  }, []);

  // 画出来之后按真实宽高校正位置：默认在元素下方居中；靠窗口左边时与按钮
  // 左边对齐往右展开，靠右边时与按钮右边对齐往左展开。下面放不下就翻到上面，
  // 上面也放不下就贴着底边。标了 `data-tip-pos="above"` 的区域优先上方。
  useLayoutEffect(() => {
    if (!tip) return;
    const node = bubble.current;
    const el = anchor.current;
    if (!node || !el || !el.isConnected) {
      setTip(null);
      return;
    }
    const r = el.getBoundingClientRect();
    const w = node.offsetWidth;
    const h = node.offsetHeight;
    const vw = window.innerWidth;
    const vh = window.innerHeight;

    // 横向：优先居中；靠边时把提示框和按钮的对应边对齐，让它朝窗口里展开。
    // 不能只做居中后夹紧——最右侧的提示会被夹在右边，可用宽度被压没，
    // 中文就排成一字一行的竖列。
    let x = r.left + r.width / 2 - w / 2;
    if (x < MARGIN) {
      // 左边放不下：与按钮左边对齐，往右展开。
      x = r.left;
    } else if (x + w > vw - MARGIN) {
      // 右边放不下：与按钮右边对齐，往左展开。
      x = r.right - w;
    }
    x = Math.min(
      Math.max(x, MARGIN),
      Math.max(vw - w - MARGIN, MARGIN),
    );
    const below = r.bottom + GAP;
    const above = r.top - h - GAP;
    let y: number;
    if (tip.above && r.top >= MARGIN) {
      // 上方优先：即使差一两个像素放不下，也压到上边距画出来，绝不回退到
      // 会被原生子视图盖住的下方。浏览器地址栏的按钮就属于这种情况。
      y = Math.max(above, MARGIN);
    } else if (below + h > vh - MARGIN) {
      y = above >= MARGIN ? above : Math.max(vh - h - MARGIN, MARGIN);
    } else {
      y = below;
    }
    node.style.left = `${x}px`;
    node.style.top = `${y}px`;
  }, [tip]);

  if (!tip) return null;
  return (
    <div
      ref={bubble}
      role="tooltip"
      className="pointer-events-none fixed z-[70] w-max max-w-[280px] whitespace-pre-line break-words rounded-md border border-line/60 bg-ink px-2 py-1 text-[11px] leading-snug text-canvas shadow-lg"
      // 首帧先放在锚点附近；拍上去之前 useLayoutEffect 就会改成最终位置。
      style={{ left: tip.x, top: tip.y }}
    >
      {tip.text}
    </div>
  );
}
