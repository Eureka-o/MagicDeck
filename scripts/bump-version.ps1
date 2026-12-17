param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version,

    [switch]$UpdateChangelog
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$parts = $Version.Split('.')
$major = [int]$parts[0]
$minor = [int]$parts[1]
$patch = [int]$parts[2]
$dot4 = "$Version.0"
$comma4 = "$major,$minor,$patch,0"

$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$utf8Bom = [System.Text.UTF8Encoding]::new($true)

function Update-TextFile {
    param(
        [string]$Path,
        [scriptblock]$Transform,
        [System.Text.Encoding]$Encoding = $utf8NoBom
    )
    $raw = [System.IO.File]::ReadAllText($Path)
    $updated = & $Transform $raw
    if ($updated -ceq $raw) {
        throw "Expected version pattern was not found in $Path"
    }
    [System.IO.File]::WriteAllText($Path, $updated, $Encoding)
}

# 1. Cargo.toml ([package] version)
Update-TextFile -Path (Join-Path $repoRoot 'Cargo.toml') -Transform {
    param($s)
    ([regex]'(?ms)(^\[package\][^\[]*?^version\s*=\s*")\d+\.\d+\.\d+(")').Replace($s, "`${1}$Version`$2", 1)
}

# 2. Cargo.lock (magicdeck package only)
Update-TextFile -Path (Join-Path $repoRoot 'Cargo.lock') -Transform {
    param($s)
    ([regex]'(?ms)(^\[\[package\]\]\r?\nname\s*=\s*"magicdeck"\r?\nversion\s*=\s*")\d+\.\d+\.\d+(")').Replace($s, "`${1}$Version`$2", 1)
}

# 3. app.rc
Update-TextFile -Path (Join-Path $repoRoot 'app.rc') -Transform {
    param($s)
    $r = [regex]::Replace($s, 'FILEVERSION \d+,\d+,\d+,\d+', "FILEVERSION $comma4")
    $r = [regex]::Replace($r, 'PRODUCTVERSION \d+,\d+,\d+,\d+', "PRODUCTVERSION $comma4")
    $r = [regex]::Replace($r, '"FileVersion", "\d+\.\d+\.\d+\.\d+\\0"', "`"FileVersion`", `"$dot4\0`"")
    [regex]::Replace($r, '"ProductVersion", "\d+\.\d+\.\d+\\0"', "`"ProductVersion`", `"$Version\0`"")
}

# 4. app.manifest
Update-TextFile -Path (Join-Path $repoRoot 'app.manifest') -Transform {
    param($s)
    ([regex]'(<assemblyIdentity\s+version=")\d+\.\d+\.\d+\.\d+(")').Replace($s, "`${1}$dot4`$2", 1)
}

# 5. installer/MagicDeck.nsi (preserve UTF-8 BOM)
Update-TextFile -Path (Join-Path $repoRoot 'installer\MagicDeck.nsi') -Encoding $utf8Bom -Transform {
    param($s)
    ([regex]'(!define APP_VERSION ")\d+\.\d+\.\d+(")').Replace($s, "`${1}$Version`$2", 1)
}

if ($UpdateChangelog) {
    $changelogPath = Join-Path $repoRoot 'CHANGELOG.md'
    $date = (Get-Date).ToString('yyyy-MM-dd')
    $header = "## [v$Version] - $date"
    if (Test-Path -LiteralPath $changelogPath) {
        $existing = [System.IO.File]::ReadAllText($changelogPath, $utf8NoBom)
        if ($existing -notmatch [regex]::Escape("## [v$Version]")) {
            $inserted = ([regex]'(?m)(?=^## \[)').Replace($existing, "$header`r`n- Pending release notes.`r`n`r`n", 1)
            [System.IO.File]::WriteAllText($changelogPath, $inserted, $utf8NoBom)
        }
    }
}

Write-Host "Bumped MagicDeck version to $Version ($dot4)"
Write-Host "Next steps:"
Write-Host "  1. Run cargo test && build release binary"
Write-Host "  2. git add -A && git commit -m `"chore(release): v$Version`""
Write-Host "  3. git tag -a v$Version -m `"MagicDeck v$Version`""
