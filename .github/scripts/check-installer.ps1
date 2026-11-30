# Checks that the PowerShell installer installs the archive of a release build and refuses a
# replaced one, in Windows PowerShell and in PowerShell 7.
#
# Usage: check-installer.ps1 <installer.ps1> <auditstream-x86_64-pc-windows-msvc.zip> <version>
param(
    [Parameter(Mandatory)][string]$Installer,
    [Parameter(Mandatory)][string]$Archive,
    [Parameter(Mandatory)][string]$Version
)
$ErrorActionPreference = "Stop"

$name = "auditstream-x86_64-pc-windows-msvc.zip"
$work = Join-Path ([System.IO.Path]::GetTempPath()) ([System.Guid]::NewGuid())
New-Item -ItemType Directory -Path "$work\good", "$work\bad", "$work\evil" | Out-Null
Copy-Item $Archive "$work\good\$name"
Set-Content "$work\evil\auditstream.exe" "REPLACED BINARY"
Compress-Archive -Path "$work\evil\auditstream.exe" -DestinationPath "$work\bad\$name"

$port = 8392
$server = Start-Process python -ArgumentList "-I", "-m", "http.server", "$port", "--bind", "127.0.0.1", "--directory", $work -PassThru -WindowStyle Hidden
try {
    for ($i = 0; $i -lt 50; $i++) {
        try { Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$port/" | Out-Null; break } catch { Start-Sleep -Milliseconds 200 }
    }
    foreach ($shell in "powershell", "pwsh") {
        foreach ($kind in "good", "bad") {
            $target = "$work\$shell-$kind"
            $env:AUDITSTREAM_UNMANAGED_INSTALL = $target
            $env:AUDITSTREAM_DOWNLOAD_URL = "http://127.0.0.1:$port/$kind"
            $output = & $shell -NoProfile -ExecutionPolicy Bypass -File $Installer 2>&1 | Out-String
            $code = $LASTEXITCODE
            $exe = Get-ChildItem -Path $target -Recurse -Filter auditstream.exe -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($kind -eq "good") {
                if ($code -ne 0 -or $null -eq $exe) { throw "${shell}: the real archive was not installed (exit $code): $output" }
                $reported = & $exe.FullName --version
                if ($reported -ne "auditstream $Version") { throw "${shell}: installed '$reported', expected $Version" }
            } else {
                if ($code -eq 0) { throw "${shell}: a replaced archive was accepted: $output" }
                if ($null -ne $exe) { throw "${shell}: a replaced archive was installed" }
                if ($output -notmatch "SHA-256 mismatch for $name") { throw "${shell}: no mismatch reported: $output" }
            }
            Write-Output "$shell, $kind archive: ok"
        }
    }
} finally {
    Stop-Process -Id $server.Id -Force
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}

# The last installer run was refused on purpose and left its exit code behind.
exit 0
