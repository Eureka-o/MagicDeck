param(
    [Parameter(Mandatory=$true)]
    [ValidateSet('Prepare','CheckRemoval','SelfTest')]
    [string] $Mode
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$uninstallKey = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MagicDeck'
$protectedSubdirectories = @('config','state','diagnostics','cleanup')
$trusted = @(
    'S-1-5-18', 'S-1-5-32-544',
    'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
)
$ownerSection = [Security.AccessControl.AccessControlSections]::Owner
$accessSection = [Security.AccessControl.AccessControlSections]::Access
$sections = $ownerSection -bor $accessSection

function Normalize-InstallPath([string] $Path) {
    if ($Path -notmatch '^[A-Za-z]:\\' -or $Path -match '[\x00-\x1f"<>|?*/]' -or
        $Path.Substring(2).Contains(':') -or $Path -match '(?:^|\\)\.{1,2}(?:\\|$)') {
        throw 'MagicDeck requires a local, absolute installation path.'
    }
    $normalized = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    if ((Split-Path -Leaf $normalized) -ine 'MagicDeck') {
        throw 'The selected installation folder must be named MagicDeck.'
    }
    foreach ($segment in ($normalized.Substring(3) -split '\\')) {
        if ($segment.EndsWith('.') -or $segment.EndsWith(' ')) {
            throw 'The installation path contains an ambiguous Windows folder name.'
        }
    }
    return $normalized
}

function Test-SafePermissions([int64] $Mask, [bool] $VolumeRoot, [bool] $RegistryKey) {
    if ($RegistryKey) {
        return (($Mask -band (-bnot 0xa0020019L)) -eq 0)
    }
    if ($VolumeRoot) {
        # Trust the volume's root only as an ancestor; its own delete bit does not
        # grant DELETE_CHILD on an existing protected Program Files directory.
        return (($Mask -band 0x500c0040L) -eq 0)
    }
    return (($Mask -band (-bnot 0xa01200a9L)) -eq 0)
}

function Assert-Acl($Acl, [string] $Label, [bool] $VolumeRoot=$false, [bool] $RegistryKey=$false) {
    $owner = $Acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($owner -notin $trusted -or -not $Acl.AreAccessRulesCanonical) {
        throw "$Label has an untrusted owner or access list."
    }
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($Acl.GetSecurityDescriptorBinaryForm(),0)
    if ($null -eq $descriptor.DiscretionaryAcl) { throw "$Label has no discretionary access list." }
    foreach ($ace in $descriptor.DiscretionaryAcl) {
        if ($ace.AceType -eq [Security.AccessControl.AceType]::AccessDenied) { continue }
        if ($ace.AceType -ne [Security.AccessControl.AceType]::AccessAllowed) {
            throw "$Label uses an unsupported access rule."
        }
        if ($ace.SecurityIdentifier.Value -in $trusted -or
            (([int]$ace.AceFlags -band [int][Security.AccessControl.AceFlags]::InheritOnly) -ne 0)) { continue }
        $mask = [int64]$ace.AccessMask -band 0xffffffffL
        if (-not (Test-SafePermissions $mask $VolumeRoot $RegistryKey)) {
            throw "$Label grants modification or replacement rights to a non-administrative account."
        }
    }
}

function Read-ItemIfPresent([string] $Path) {
    try { return Get-Item -LiteralPath $Path -Force -ErrorAction Stop }
    catch [System.Management.Automation.ItemNotFoundException] { return $null }
}

function Assert-SafeItem($Item, [bool] $VolumeRoot=$false) {
    if (($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing redirected installation item: $($Item.FullName)"
    }
    Assert-Acl (Get-Acl -LiteralPath $Item.FullName) $Item.FullName $VolumeRoot
}

function Assert-InstallTree([string] $InstallPath) {
    # Do not follow a reparse point even while checking the ancestors.
    $root = [IO.Path]::GetPathRoot($InstallPath)
    $volume = Get-Item -LiteralPath $root -Force
    Assert-SafeItem $volume $true
    $current = $root
    $segments = $InstallPath.Substring($root.Length) -split '\\'
    for ($i=0; $i -lt $segments.Count; $i++) {
        $current = Join-Path $current $segments[$i]
        $item = Read-ItemIfPresent $current
        if ($null -eq $item -and $i -eq $segments.Count-1) { return $false }
        if ($null -eq $item -or -not $item.PSIsContainer) {
            throw "The parent installation folder must already exist and be protected: $current"
        }
        Assert-SafeItem $item
    }

    $dirs = [Collections.Generic.Queue[string]]::new()
    $dirs.Enqueue($InstallPath)
    $checked = 0
    while ($dirs.Count -ne 0) {
        $dir = $dirs.Dequeue()
        foreach ($item in Get-ChildItem -LiteralPath $dir -Force) {
            if (++$checked -gt 16384) { throw 'Too many files to verify the installation safely.' }
            Assert-SafeItem $item
            if ($item.PSIsContainer) { $dirs.Enqueue($item.FullName) }
        }
    }
    return $true
}

function Assert-ExistingProduct([string] $InstallPath) {
    foreach ($name in $protectedSubdirectories) {
        $item = Read-ItemIfPresent (Join-Path $InstallPath $name)
        if ($item -and -not $item.PSIsContainer) {
            throw "An installed MagicDeck data path is not a directory: $name"
        }
    }
    $agent = Read-ItemIfPresent (Join-Path $InstallPath 'MagicDeck.exe')
    if ($agent) {
        if ($agent.PSIsContainer -or $agent.VersionInfo.ProductName -ne 'MagicDeck') {
            throw 'The install path contains a different application.'
        }
        return
    }
    $items = @(Get-ChildItem -LiteralPath $InstallPath -Force)
    if ($items.Where({-not $_.PSIsContainer -or $_.Name -notin $protectedSubdirectories}).Count -gt 0 -or
        $items.Where({@(Get-ChildItem -LiteralPath $_.FullName -Force).Count -gt 0}).Count -gt 0) {
        throw 'The folder does not contain a verifiable MagicDeck installation. It was not changed.'
    }
}

function Protect-Installation([Microsoft.Win32.RegistryKey] $Base, [string] $InstallPath) {
    $dirSecurity = [Security.AccessControl.DirectorySecurity]::new()
    $dirSecurity.SetSecurityDescriptorSddlForm(
        'O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)', $sections
    )
    $protected = @($InstallPath)
    foreach ($name in $protectedSubdirectories) { $protected += Join-Path $InstallPath $name }
    foreach ($folder in $protected) {
        if ($null -eq (Read-ItemIfPresent $folder)) {
            [void][IO.Directory]::CreateDirectory($folder, $dirSecurity)
        } else {
            [IO.Directory]::SetAccessControl($folder, $dirSecurity)
        }
        Assert-SafeItem (Get-Item -LiteralPath $folder -Force)
    }

    $keySecurity = [Security.AccessControl.RegistrySecurity]::new()
    $keySecurity.SetSecurityDescriptorSddlForm(
        'O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;BU)', $sections
    )
    $check = [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree
    $key = $Base.OpenSubKey($uninstallKey,$check,[Security.AccessControl.RegistryRights]::FullControl)
    if ($null -eq $key) {
        $created = $Base.CreateSubKey($uninstallKey,$check,[Microsoft.Win32.RegistryOptions]::None,$keySecurity)
        if ($null -ne $created) { $created.Dispose() }
        $key = $Base.OpenSubKey($uninstallKey,$check,[Security.AccessControl.RegistryRights]::FullControl)
    }
    if ($null -eq $key) { throw 'Unable to open the MagicDeck uninstall key for protection.' }
    try {
        $key.SetAccessControl($keySecurity)
        Assert-Acl ($key.GetAccessControl($sections)) 'MagicDeck uninstall registry key' $false $true
        $key.SetValue('InstallLocation',$InstallPath,[Microsoft.Win32.RegistryValueKind]::String)
        if ([string]$key.GetValue('InstallLocation') -ine $InstallPath) {
            throw 'The protected install location could not be verified.'
        }
    } finally { $key.Dispose() }
}

if ($Mode -eq 'SelfTest') {
    if ((Normalize-InstallPath 'D:\Program Files\MagicDeck\') -ne 'D:\Program Files\MagicDeck') {
        throw 'Existing custom Program Files path was not preserved.'
    }
    foreach ($bad in @('\\server\share\MagicDeck','C:\Windows','D:\Apps\..\MagicDeck','D:\Apps\MagicDeck:stream')) {
        $refused = $false
        try { [void](Normalize-InstallPath $bad) } catch { $refused = $true }
        if (-not $refused) { throw "Unexpected install path accepted: $bad" }
    }
    if (-not (Test-SafePermissions 0x001301bfL $true $false) -or
        (Test-SafePermissions 0x001301ffL $true $false) -or
        -not (Test-SafePermissions 0x001200a9L $false $false) -or
        (Test-SafePermissions 0x001301bfL $false $false) -or
        (Test-SafePermissions 0x0003001fL $false $true) -or
        -not (Test-SafePermissions 0x00020019L $false $true)) {
        throw 'The installer permission policy accepted a writable object or rejected a reader.'
    }
    $testAcl = [Security.AccessControl.RegistrySecurity]::new()
    $testAcl.SetSecurityDescriptorSddlForm('O:BAD:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;BU)', $sections)
    Assert-Acl $testAcl 'Synthetic MagicDeck registry key' $false $true
    $testAcl.SetSecurityDescriptorSddlForm('O:BAD:P(A;CI;KA;;;BA)(A;;0x3001f;;;AU)', $sections)
    $refused = $false
    try { Assert-Acl $testAcl 'Synthetic writable key' $false $true } catch { $refused = $true }
    if (-not $refused) { throw 'The writable synthetic key must be rejected.' }
    Write-Output 'MagicDeck installer policy self-test passed.'
    exit 0
}

try {
    $selected = Normalize-InstallPath $env:MD_INSTDIR
    $machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
        [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64
    )
    try {
        $registered = $machine.OpenSubKey($uninstallKey)
        if ($registered) {
            try {
                $previous = Normalize-InstallPath ([string]$registered.GetValue('InstallLocation'))
            } finally { $registered.Dispose() }
            if ($previous -ine $selected) {
                throw "Install in the existing MagicDeck location: $previous. This installer does not move backups."
            }
        }
        $present = Assert-InstallTree $selected
        if ($present) { Assert-ExistingProduct $selected }
        if ($Mode -eq 'CheckRemoval') {
            if (-not $present) { throw 'The MagicDeck install directory could not be verified.' }
            if (Read-ItemIfPresent (Join-Path $selected 'state\takeover-backup.json')) {
                throw 'Restore the original HONOR services from MagicDeck before uninstalling. The recovery journal was preserved.'
            }
        } else {
            Protect-Installation $machine $selected
        }
    } finally { $machine.Dispose() }
} catch {
    [Console]::WriteLine($_.Exception.Message)
    exit 1
}
exit 0

