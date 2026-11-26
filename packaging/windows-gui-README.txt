thegn portable Windows GUI package

Run bin\thegn-gui.exe --demo to start the GUI without a daemon.
Run bin\thegn.exe --help for daemon and CLI commands.

The packaged GUI used by windows-gui-launch-fixture.ps1 must be built with
the GUI's a11y feature so the fixture can observe connection status through
Windows UI Automation. PackageDir can be relative to the invoking PowerShell
location, including an extraction directory with spaces; executable paths are
resolved before the children start in their isolated working directory. The
fixture's normal run starts the staged daemon on a unique named pipe and waits
for that pipe without consuming a client connection. It passes only after the
launched GUI process exposes the "Done notification: Connected to the daemon"
accessibility status, including the GUI's repeated-toast label. The -FailureCase run omits the daemon and requires the
launched GUI process to expose a daemon error containing its selected pipe;
a connected status from that GUI fails the case, even if a selected-pipe error
was already observed. Lost UI Automation, a vanished launched window, or process
exit fails the observation instead of counting as a negative result. UI Automation discovers the
launched process's top-level window and searches only its subtree, so another
connected GUI on the desktop cannot satisfy either check. Fixture paths and
environment overrides apply only to the fixture's child processes. Setup and
teardown are checked, and the fixture reports failure if either child or its
temporary root remains.

After a selected-pipe failure, each later sample must still expose the
thegn-owned AccessKit root marker. Native title-bar elements, blank names, and
expired error text cannot keep the failure observation alive. Polling includes
one final UI Automation sample after the bounded wait reaches its deadline.

This package contains the GUI and thegn built for the same Windows target.
GUI fonts and renderer shaders are compiled into the GUI executable; no
external font, shader, or runtime resource directory is required. The GUI's
DejaVu and Twemoji font licenses are included in the project notices and
source distribution.

Live Windows launch acceptance
------------------------------
From the repository root in Windows PowerShell, set PackageDir to the
directory containing the extracted package, then run both live-launch cases:

    $PackageDir = (Resolve-Path 'C:\path\to\extracted\thegn-windows').Path
    & .\packaging\windows-gui-launch-fixture.ps1 -PackageDir $PackageDir -ObserveSeconds 10
    & .\packaging\windows-gui-launch-fixture.ps1 -PackageDir $PackageDir -ObserveSeconds 10 -FailureCase

The first command launches the GUI against an isolated daemon. The second
launches without a daemon and checks the selected-pipe failure. The source
fixture is packaging/windows-gui-launch-fixture.ps1; its observation logic is
packaging/windows_gui_observation.psm1. Run these commands on an interactive
Windows desktop after the coordinator's reproducible cross-host checks.

The GUI's local daemon client uses Unix sockets on Unix and named pipes on
Windows. To select a specific Windows daemon, pass its pipe name using
--socket or THEGN_CONTROL_SOCKET. The daemon and GUI must use the same pipe.
