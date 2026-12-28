; 安装/升级结束后，让资源管理器重新读 Kivai 的 exe 和快捷方式图标。
;
; 为什么需要这个钩子：
; - Tauri 的 NSIS 模板在 /UPDATE 升级时，CreateOrUpdateDesktopShortcut /
;   CreateOrUpdateStartMenuShortcut 看到 $UpdateMode = 1 就直接 Return，
;   桌面和开始菜单的 .lnk 不会重建；
; - 手动覆盖安装时，桌面快捷方式是在“完成页”才创建的，比 POSTINSTALL 还晚；
; - 两种情况下安装器都不会通知 shell 刷新图标缓存，所以 exe 换了新图标，
;   桌面仍可能一直显示旧图。
;
; 这里只处理“已经存在的”快捷方式：用户首次安装时如果没勾桌面快捷方式，
; 不会被强行补一个；任务栏/开始屏幕的固定项是另一份 .lnk，这里也不碰。
!macro NSIS_HOOK_POSTINSTALL
  ; 升级兼容（2026-11-01）：内置插件 `kivai_mcp` 已从发布包里删除，但 NSIS
  ; 升级只覆盖/新增文件，不会删旧目录。不清掉的话老用户安装目录里会一直留着
  ; 这份清单，启动时虽然会被发现层跳过，但白白占一格、也容易被误认为还在用。
  ${If} ${FileExists} "$INSTDIR\ExtensionPlugin\kivai_mcp"
    RMDir /r "$INSTDIR\ExtensionPlugin\kivai_mcp"
  ${EndIf}

  StrCpy $R9 0

  ${If} ${FileExists} "$DESKTOP\${PRODUCTNAME}.lnk"
    ; 重写一遍：既刷新图标，也顺带修正指向旧安装目录的快捷方式。
    ; 显式写 IconLocation，避免继续沿用 .lnk 里缓存的旧图标路径。
    CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe" "" "$INSTDIR\${MAINBINARYNAME}.exe" 0
    !insertmacro SetLnkAppUserModelId "$DESKTOP\${PRODUCTNAME}.lnk"
    System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x00001005, w "$DESKTOP\${PRODUCTNAME}.lnk", i 0)'
    StrCpy $R9 1

    ; 手动覆盖安装时，完成页还会再调一次 CreateOrUpdateDesktopShortcut，
    ; 那一次没有图标通知，会把上面刚写好的 .lnk 又覆盖掉。
    ; 这里临时把它挡掉；首次安装时这个分支不会进来，完成页照常创建。
    StrCpy $NoShortcutMode 1
  ${EndIf}

  ; 开始菜单的快捷方式在 POSTINSTALL 之前就已经创建/保留，直接刷新这一份。
  !if "${STARTMENUFOLDER}" != ""
    ${If} ${FileExists} "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk"
      CreateShortcut "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe" "" "$INSTDIR\${MAINBINARYNAME}.exe" 0
      !insertmacro SetLnkAppUserModelId "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk"
      System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x00001005, w "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk", i 0)'
      StrCpy $R9 1
    ${EndIf}
  !else
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}.lnk"
      CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe" "" "$INSTDIR\${MAINBINARYNAME}.exe" 0
      !insertmacro SetLnkAppUserModelId "$SMPROGRAMS\${PRODUCTNAME}.lnk"
      System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x00001005, w "$SMPROGRAMS\${PRODUCTNAME}.lnk", i 0)'
      StrCpy $R9 1
    ${EndIf}
  !endif

  ; 让 shell 丢掉这个 exe 自己的图标缓存，再做一次整体刷新。
  ; SHCNE_UPDATEITEM = 0x2000，SHCNF_PATHW | SHCNF_FLUSH = 0x1005；
  ; SHCNE_ASSOCCHANGED = 0x08000000，SHCNF_FLUSH = 0x1000。
  System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x00001005, w "$INSTDIR\${MAINBINARYNAME}.exe", i 0)'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0x00001000, i 0, i 0)'

  ; 最后重建一次图标缓存；不杀 Explorer，也不关用户已经打开的窗口。
  ; 只有确实刷新过快捷方式时才跑，首次安装且没有快捷方式的话跳过。
  ${If} $R9 = 1
    nsExec::ExecToLog '"$SYSDIR\ie4uinit.exe" -show'
  ${EndIf}
!macroend
