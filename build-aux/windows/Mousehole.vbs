' Runs Mousehole.cmd without a console window.
Set shell = CreateObject("WScript.Shell")
folder = CreateObject("Scripting.FileSystemObject").GetParentFolderName(WScript.ScriptFullName)
shell.Run """" & folder & "\Mousehole.cmd""", 0, False
