import { useLayoutEffect, useRef } from "react";

/** 会话行选中时挂上的标记；一个滚动容器里同一时刻最多一个。 */
export const FLOW_ACTIVE_ATTR = "data-kivai-flow-active";

/**
 * 会话列表的「流动」选中块。
 *
 * 挂在滚动容器里当第一个子元素（容器要 `relative`、且开着 `overflow-y-auto`）；
 * 容器里被标了 `FLOW_ACTIVE_ATTR` 的行就是目标。选中底色不再画在行上，而是
 * 由这一块垫在行下面：换行时只动这一块，选中块从旧位置滑到新位置，行上的字
 * 始终压在它上面（行本身 `relative`）。
 *
 * 位置用**滚动内容坐标**（量到的视口偏移再加上 `scrollTop`）：块是滚动内容
 * 的一部分，列表滚动时跟着一起走，不用在滚动事件里重算。侧栏拖宽、窗口缩放
 * 这类容器尺寸变化由 `ResizeObserver` 兜底；列表内容变了由父组件重渲染带一遍
 * （这个组件没有 props，父组件每次渲染它也会渲染）。
 *
 * 首次出现和被隐藏后再次出现时不做位移过渡：先关掉 transition 摆到位，再恢复，
 * 只留一层淡入，免得从上一个位置「飞过来」。
 */
export function FlowingSelection() {
  const ref = useRef<HTMLDivElement>(null);
  const shown = useRef(false);

  useLayoutEffect(() => {
    const el = ref.current;
    const box = el?.parentElement;
    if (!el || !box) return;

    function measure() {
      if (!el || !box) return;
      const row = box.querySelector<HTMLElement>(`[${FLOW_ACTIVE_ATTR}]`);
      if (!row) {
        // 淡出的同时把盒子收回原点。这块是绝对定位、参与滚动区计算：
        // 留着上一次的宽高/位置的话，侧栏拖窄之后（或者当前没有任何
        // 高亮行时）它会探出右边界，给列表撑出一条用不上的横向滚动条。
        if (shown.current) el.style.opacity = "0";
        el.style.width = "0px";
        el.style.height = "0px";
        el.style.transform = "translate3d(0, 0, 0)";
        shown.current = false;
        return;
      }
      const rowRect = row.getBoundingClientRect();
      const boxRect = box.getBoundingClientRect();
      const left = rowRect.left - boxRect.left + box.scrollLeft;
      const top = rowRect.top - boxRect.top + box.scrollTop;
      const first = !shown.current;

      if (first) el.style.transition = "none";
      el.style.transform = `translate3d(${left}px, ${top}px, 0)`;
      el.style.width = `${rowRect.width}px`;
      el.style.height = `${rowRect.height}px`;
      if (first) {
        // 强制一次样式计算：否则「关过渡」和「摆位置」会被合并成一次，
        // 恢复过渡后位置还是会被动画出来。
        void el.offsetWidth;
        el.style.transition = "";
      }
      el.style.opacity = "1";
      shown.current = true;
    }

    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(box);
    return () => observer.disconnect();
  });

  return <div ref={ref} aria-hidden="true" className="kivai-flow-select" />;
}
