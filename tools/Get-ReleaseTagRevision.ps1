[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][ValidatePattern('^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$')][string]$Repository,
    [Parameter(Mandatory = $true)][ValidatePattern('^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')][string]$Tag
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$endpoint = "repos/$Repository/git/ref/tags/$Tag"
for ($depth = 0; $depth -lt 8; $depth++) {
    # Always query GitHub, rather than trusting a local tag fetched earlier in the run. Release
    # verification and publication invoke this separately so moved tags fail the final check.
    $json = & gh api --method GET $endpoint
    if ($LASTEXITCODE -ne 0) { throw 'Could not query the remote release tag.' }
    $response = $json | ConvertFrom-Json
    $object = $response.object
    if ($object.sha -isnot [string] -or $object.sha -cnotmatch '^[0-9a-f]{40}$') {
        throw 'Remote release tag returned an invalid Git object identity.'
    }
    if ($object.type -ceq 'commit') {
        return $object.sha
    }
    if ($object.type -cne 'tag') { throw 'Remote release tag does not resolve to a commit.' }
    $endpoint = "repos/$Repository/git/tags/$($object.sha)"
}
throw 'Remote release tag exceeds the annotated-tag depth limit.'
