!macro NSIS_HOOK_POSTUNINSTALL
  ; 卸载时清理当前用户开机自启动项及任务管理器审批记录，避免残留幽灵项
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Agents Dashboard"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Agents Dashboard"
  ClearErrors
!macroend
