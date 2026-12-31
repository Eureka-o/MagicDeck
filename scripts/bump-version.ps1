param(
    [Parameter(Mandatory=$true)]
    # Project release convention: stable X.Y.Z or explicit alpha.N/beta.N/rc.N.
    # Build metadata remains separate in the embedded Git/build date fields.
    [ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-(?:alpha|beta|rc)\.(?:0|[1-9][0-9]*))?$')]
    [string]$Version,
    [switch]$UpdateChangelog
)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
$repoRoot=Split-Path -Parent $PSScriptRoot
$core=($Version -split '-',2)[0]
$parts=$core.Split('.')
$major=[uint64]$parts[0];$minor=[uint64]$parts[1];$patch=[uint64]$parts[2]
if($major -gt 65535 -or $minor -gt 65535 -or $patch -gt 65535){throw 'PE numeric version components must fit 16 bits'}
$dot4="$core.0";$comma4="$major,$minor,$patch,0"
$utf8=[Text.UTF8Encoding]::new($false)
$pending=[ordered]@{}
function Read-RepoFile([string]$Relative){
    return [IO.File]::ReadAllText((Join-Path $repoRoot $Relative))
}
function Replace-One([string]$Text,[string]$Pattern,[string]$Value,[string]$Label){
    $matches=[regex]::Matches($Text,$Pattern)
    if($matches.Count -ne 1){throw "$Label expected exactly one version field; found $($matches.Count)"}
    $m=$matches[0]
    return $Text.Substring(0,$m.Index)+$m.Groups[1].Value+$Value+$m.Groups[2].Value+$Text.Substring($m.Index+$m.Length)
}
# Validate all source fields before writing any. Unchanged numeric core is
# expected for beta bump 0.9.0 -> 0.9.0-beta.3, not an error.
$pending['Cargo.toml']=Replace-One (Read-RepoFile 'Cargo.toml') '(?ms)(^\[package\][^\[]*?^version\s*=\s*")[^"]+(")' $Version 'Cargo package'
$pending['Cargo.lock']=Replace-One (Read-RepoFile 'Cargo.lock') '(?ms)(^\[\[package\]\]\r?\nname\s*=\s*"magicdeck"\r?\nversion\s*=\s*")[^"]+(")' $Version 'Cargo lock root package'
$rc=Read-RepoFile 'app.rc'
$rc=Replace-One $rc '(?m)^(FILEVERSION )\d+,\d+,\d+,\d+(\r?)$' $comma4 'PE file numeric'
$rc=Replace-One $rc '(?m)^(PRODUCTVERSION )\d+,\d+,\d+,\d+(\r?)$' $comma4 'PE product numeric'
$rc=Replace-One $rc '("FileVersion", ")[^"]+(\\0")' $dot4 'PE FileVersion text'
$rc=Replace-One $rc '("ProductVersion", ")[^"]+(\\0")' $Version 'PE ProductVersion text'
$pending['app.rc']=$rc
$pending['app.manifest']=Replace-One (Read-RepoFile 'app.manifest') '(<assemblyIdentity\s+version=")\d+\.\d+\.\d+\.\d+(")' $dot4 'Manifest numeric'
# Historical installer/MagicDeck.nsi stays unchanged: no longer a release artifact.
if($UpdateChangelog){
    $old=Read-RepoFile 'CHANGELOG.md'
    $date=(Get-Date).ToString('yyyy-MM-dd')
    $header="## [v$Version] - $date"
    if($old -notmatch [regex]::Escape("## [v$Version]")){
        $first=[regex]::Match($old,'(?m)^## \[')
        if(!$first.Success){throw 'CHANGELOG section anchor missing'}
        $nl=[Environment]::NewLine
        $pending['CHANGELOG.md']=$old.Substring(0,$first.Index)+$header+$nl+'- Pending verified release notes (do not publish yet).'+$nl+$nl+$old.Substring($first.Index)
    }
}
foreach($entry in $pending.GetEnumerator()){
    $path=Join-Path $repoRoot $entry.Key
    if([IO.File]::ReadAllText($path) -cne $entry.Value){[IO.File]::WriteAllText($path,$entry.Value,$utf8)}
}
Write-Host "Prepared MagicDeck $Version (PE numeric $dot4). Review the diff; run locked tests and native validation before any release. No Git tag created."
