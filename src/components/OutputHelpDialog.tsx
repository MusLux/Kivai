import { PanelHelpDialog } from "./PanelHelpDialog";

/**
 * 产出面板标题旁「?」打开的说明。
 *
 * 原来这些字直接铺在面板标题下面（用户 2026-10-30 要求收进这里）：
 * 面板要一眼看到列表，规则和解释只在用户想弄清楚时出现。
 */
export function OutputHelpDialog({ onClose }: { onClose: () => void }) {
  return (
    <PanelHelpDialog title="产出说明" onClose={onClose}>
      <section>
        <p>
          所有会话的产物都在这里，共用一个列表。只有 AI 明确登记过的成果会进来——
          写好的文档、生成或处理过的图片、整理过的目录；它只是读来参考的文件不会出现。
          登记过的视频、音频等媒体也会显示在做出它的那一轮消息结果区。
        </p>
      </section>

      <section>
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">怎么打开</h3>
        <ul className="list-disc space-y-1 pl-5 text-muted">
          <li>点标题：文件用默认程序打开，文件夹直接打开。</li>
          <li>行里的按钮：用默认程序打开、在文件夹中显示。</li>
          <li>「回到对话」：跳到做出它的那一轮，看当时是怎么做的。</li>
        </ul>
      </section>

      <section>
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">移除</h3>
        <p>
          移除只删这一条记录，<strong className="text-ink">不会删磁盘上的文件</strong>。
          单条点一下就移除；统计行右侧的批量清理会先弹确认框，一次清掉勾选的多条。
          登记之后文件被移动或删除了的话，这一行会标「不在了」，可以点
          「在文件夹中显示」去它原来的目录看看。
        </p>
      </section>

      <section className="border-t border-line/60 pt-4">
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">还没有产出时</h3>
        <p className="text-muted">
          让 AI 写一份文档、做一张图或者整理一个目录，它做完之后会在这里留一条记录。
        </p>
      </section>
    </PanelHelpDialog>
  );
}
