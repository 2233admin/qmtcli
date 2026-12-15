*** Begin Todo
INIT "Invoke exact hook-install subcommand once on the Ryugi artifacts launcher path" "The hook-install command executes successfully and applies its side effects" "Hook is installed and verified as active in the launcher"
PHASE "Hook Installation"
ADD "Read the ryugi.cjs launcher" "Examine the script to confirm the hook-install command, arguments, and any platform-specific logic or asset support" 8
ADD "Verify win32 asset exclusion" "Check source for supported assets, win32 handling, and what happens when asset is absent" 5
ADD "Run hook-install exactly once" "Execute the precise subcommand with the provided path as the exact invocation" 5
ADD "Confirm installation" "Verify hook is installed (e.g. file updated, no error, side effects applied)" 5
*** End Todo
