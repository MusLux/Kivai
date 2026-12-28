import { memo, useState } from "react";
import type { ComponentPropsWithoutRef } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import rehypeHighlight from "rehype-highlight";

/** hast 节点的最小形状。只用得到 type / tagName / properties / children / value。 */
type HastNode = {
  type: string;
  value?: string;
  tagName?: string;
  properties?: Record<string, unknown>;
  children?: HastNode[];
};

function nodeText(n: HastNode): string {
  if (n.type === "text") return n.value ?? "";
  return (n.children ?? []).map(nodeText).join("");
}

/** 从 `<pre><code class="language-ts">` 里取语言名；自动识别或没标的返回空串。 */
function codeLanguage(n?: HastNode): string {
  const code = n?.children?.find((c) => c.tagName === "code");
  const cls = code?.properties?.className;
  const names = Array.isArray(cls)
    ? cls
    : typeof cls === "string"
      ? cls.split(/\s+/)
      : [];
  const lang = names.find(
    (c): c is string => typeof c === "string" && c.startsWith("language-"),
  );
  return lang ? lang.slice("language-".length) : "";
}

/**
 * 代码块外壳：语言标签 + 复制按钮。
 *
 * 只负责这一层，语法高亮仍由 rehype-highlight 做。复制的是后面的 `node` 文本，
 * 不是渲染出来的 DOM——DOM 里被高亮切成了几十个 span，直接取 textContent 会
 * 丢掉换行和缩进。
 */
function CodeBlock({
  node,
  children,
  ...rest
}: ComponentPropsWithoutRef<"pre"> & { node?: HastNode }) {
  const [copied, setCopied] = useState(false);
  const text = node ? nodeText(node) : "";
  const lang = codeLanguage(node);

  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    } catch {
      /* 剪贴板不可用就算了 */
    }
  }

  return (
    <div className="md-code">
      <div className="md-code-head">
        <span>{lang || "代码"}</span>
        <button type="button" onClick={copy} data-tip="复制这段代码">
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <pre {...rest}>{children}</pre>
    </div>
  );
}

/**
 * 表格外面套一层可横向滚动的壳。
 *
 * 宽表格不该把整条消息流撑出横向滚动条（那条滚动条会压在输入框上方）；
 * 让表格在自己的框里滚，列的宽度保持原样，消息列的宽度不变。
 */
function TableBlock({ node: _node, ...rest }: ComponentPropsWithoutRef<"table"> & { node?: HastNode }) {
  return (
    <div className="md-table-wrap">
      <table {...rest} />
    </div>
  );
}

/**
 * Markdown 渲染。用 memo 包住：流式输出时父组件每个增量都会重渲染，
 * 但历史消息的文本没变，没必要跟着重跑一遍 Markdown 解析。
 */
export const Markdown = memo(function Markdown({ text }: { text: string }) {
  return (
    <div className="md">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        rehypePlugins={[
          // ignoreMissing：遇到没注册的语言不要抛错，原样当纯文本渲染就好
          [rehypeHighlight, { detect: true, ignoreMissing: true }],
        ]}
        components={{ pre: CodeBlock, table: TableBlock }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
});
