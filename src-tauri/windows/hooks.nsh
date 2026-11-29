; アンインストールで、Native Messaging の登録と写したホストを消す。
; 更新の入れ替えでは消さない（新しい版の起動が、登録を今の版へ揃える）。

!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
  ${AndIf} ${FileExists} "$INSTDIR\browser-host\kiroscribe-meeting-host.exe"
    ExecWait '"$INSTDIR\browser-host\kiroscribe-meeting-host.exe" --uninstall'
  ${EndIf}
!macroend
