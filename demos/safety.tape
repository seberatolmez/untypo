# Destructive commands get a red warning, and Enter never applies a fix.
Output assets/demo-safety.gif
Source demos/theme.tape
Set Height 230

Hide
Type "source demos/setup.sh"
Enter
Sleep 1s
Show

Sleep 600ms
Type "rm srv/lgos/app.log"
Sleep 2.6s
Enter
Sleep 2.4s
