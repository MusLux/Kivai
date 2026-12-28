import { useState } from "react";
import { PanelHelpDialog } from "./PanelHelpDialog";
import type { CleanupDigest } from "../types";

function relTime(ms: number): string {
  const diff = Date.now() - ms;
  const min = Math.floor(diff / 60000);
  if (min < 1) return "刚刚";
  if (min < 60) return `${min} 分钟前`;
  const h = Math.floor(min / 60);
  if (h < 24) return `${h} 小时前`;
  return `${Math.floor(h / 24)} 天前`;
}

/**
 * 「上次清理怎么样」这一行。原来在记忆面板顶部，2026-10-31 用户要求顶部只留
 * 那条简短的整理回执，清理的回执和说明一起收进「记忆说明」。
 *
 * 和 `DigestLine` 同一个取向：**删了什么是唯一能回头看的地方**（硬删、没有
 * 回收站，这是用户明确要的），所以被删的样本要真的露出来，不是只留一个数字。
 */
function CleanupLine({ digest }: { digest: CleanupDigest | null }) {
  const [showSamples, setShowSamples] = useState(false);

  if (!digest) {
    return <span>还没清理过日常记忆。系统每天检查一次，按你选的保留档位清。</span>;
  }

  // `note` 是非正常路径的交代：第一次启动的「只盖章」和出错都走这里。
  // 原样显示不自作解释——`memory.rs` 里写的那段话已经把原因说清了。
  if (digest.note) {
    return (
      <span className="selectable" data-tip={digest.note}>
        {digest.note}（{relTime(digest.at)}）
      </span>
    );
  }

  return (
    <span>
      上次清理：{digest.deleted > 0 ? `删了 ${digest.deleted} 条` : "没删任何东西"}
      {/* 原来这里写的是「留下 N 条够晋升的给梦境」，2026-10-16 改掉了：做梦和长期
          记忆都是隐藏机制，界面上不提。「够格沉淀下去的」说的是同一件事，但不说机制名。 */}
      {digest.kept > 0 && `，留下 ${digest.kept} 条够格沉淀下去的`}
      {digest.retentionDays > 0 && `（按 ${digest.retentionDays} 天档位）`}（
      {relTime(digest.at)}）
      {digest.samples.length > 0 && (
        <>
          {" "}
          <button
            onClick={() => setShowSamples((v) => !v)}
            className="cursor-pointer underline decoration-dotted hover:text-ink"
            data-tip="删掉的内容只留了前几条，就在这里"
          >
            {showSamples ? "收起" : "看删了什么"}
          </button>
          {showSamples && (
            <span className="mt-1 block selectable space-y-0.5 text-[11px]">
              {digest.samples.map((s, i) => (
                <span key={i} className="block truncate" data-tip={s}>
                  · {s}
                </span>
              ))}
            </span>
          )}
        </>
      )}
    </span>
  );
}

/**
 * 记忆面板标题旁「?」打开的说明。
 *
 * 原来面板底部常驻三段解释（用户 2026-10-30 要求收进这里）。2026-10-31 又把
 * 面板上方的提示收进来：清理回执、自动整理/清理的节奏都在这里讲；面板顶上
 * 只留一条「上次整理」的简短回执。
 */
export function MemoryHelpDialog({
  cleanup,
  onClose,
}: {
  /** 上次清理的回执。放在这里展示，面板顶部不再画。 */
  cleanup: CleanupDigest | null;
  onClose: () => void;
}) {
  return (
    <PanelHelpDialog title="记忆说明" onClose={onClose}>
      <section>
        <p>
          这里显示的是日常记忆：你在对话里提到的稳定信息，和被你纠正过的说法。
          它不分会话，所有会话共用同一份。
        </p>
        <p className="mt-1.5 text-muted">
          开了深度AI 之后，这里的大部分条目已经在后台整理进深度记忆，剩下的只是
          还没轮到。你在这里改一条，新说法会同步过去：已经晋升过的，替换它对应的
          那条深度记忆；还没晋升的，会和现有深度记忆比对，能对上就替换，对不上就
          新增一条。改过的这条仍然留在面板上，按正常保留期清理，不会因为改过就
          永久保留。深度记忆本身不在这里显示，也不能直接改。
        </p>
        <p className="mt-1.5 text-muted">
          正在等着写进长期记忆的那几条不会出现在这里——它们处理完就离开日常层了；
          批量清理也不会动它们。
        </p>
      </section>

      <section>
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">会自己变</h3>
        <p>
          每次对话时它们会拼进系统提示，后台整理也会随时更新内容——所以这里的字句
          会自己变。纯本地模型聊天时，它们不会离开本机。
        </p>
      </section>

      <section>
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">后台整理与清理</h3>
        <p>
          每轮对话结束后会自动整理一次，面板顶部那行「上次整理」就是最近一次的回执；
          整理失败或没提炼到新内容时也会写在那里。日常记忆按面板上选的保留档位清理
          （弱 7 天 / 中等 15 天 / 强 60 天），系统每天检查一次。
        </p>
        <p className="mt-1.5 text-muted">
          还没被沉淀下去、也没挂着操作标记的老条目不会被清理先删掉。带标记的条目
          如果一直没被梦境处理（比如这段时间一直没开梦境），到了档位同样会被清理
          删掉——是先写进长期记忆还是先被清理，看谁先发生。手动改过、还没同步进
          深度记忆的条目也不豁免：到档位就按日常记忆删掉，不会一直留着等同步。
        </p>
        <p className="mt-1.5 text-muted">
          <CleanupLine digest={cleanup} />
        </p>
        <p className="mt-1.5 text-muted">
          清理是直接删除、没有回收站；上面「看删了什么」能回看被删的内容。长期记忆
          不受清理影响。
        </p>
      </section>

      <section>
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">行里的标记</h3>
        <ul className="list-disc space-y-1 pl-5 text-muted">
          <li>
            <strong className="text-ink">已更正</strong>：这条被你纠正过——可能是对话里
            当场纠正，也可能是在这里手动改的。内容以你后来的说法为准；手动改的会在
            下次整理时同步进深度记忆。同步之后，以后整理仍然可以合并、改写它——你
            也可能改错，所以不是永久锁死。
          </li>
          <li>
            <strong className="text-ink">工作目录</strong>：这条提到的路径或文件名，
            是工具真的看过的东西。它和别的日常记忆一样参与对话。
          </li>
          <li>
            <strong className="text-ink">×N</strong>：被重复提到过 N 次；
            <strong className="text-ink">N 会话</strong>：来自 N 个不同的会话。
            是 0 或 1 的时候不显示。
          </li>
        </ul>
      </section>

      <section>
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">能做什么</h3>
        <ul className="list-disc space-y-1 pl-5 text-muted">
          <li>
            双击一条就能改，一条最多 80 个字符；鼠标移到行上，行尾可以删掉这一条
            （不能恢复）。改完会尽快整理一次，把新说法同步进深度记忆；深度AI 或
            做梦关着时，会等你重新打开后再处理。
          </li>
          <li>顶部的刷新按钮重新从库里读一遍，整理和清理的回执会跟着更新。</li>
          <li>
            点右上角的批量清理图标，勾选要删的日常记忆再点「清理」（会再确认一次）。
            只清这里这一层，删了不能恢复（没有回收站）；长期记忆不受影响。
          </li>
        </ul>
      </section>

      <section className="border-t border-line/60 pt-4">
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">还没有记住任何事时</h3>
        <p className="text-muted">
          聊几轮之后，AI 会自动把关于你的稳定信息挑出来放在这里，你随时可以改或删。
        </p>
      </section>
    </PanelHelpDialog>
  );
}
