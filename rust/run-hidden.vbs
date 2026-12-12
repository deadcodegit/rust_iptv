' Launch the IPTV server without a console window.
' Double-click this file (or add a shortcut to it) instead of run.bat.
' The server keeps running in the background and shows a tray icon.
Dim fso, shell, here
Set fso = CreateObject("Scripting.FileSystemObject")
Set shell = CreateObject("WScript.Shell")
here = fso.GetParentFolderName(WScript.ScriptFullName)
shell.CurrentDirectory = here
shell.Run "cmd.exe /c """ & here & "\run.bat"" --hidden", 0, False
