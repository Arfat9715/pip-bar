# Restore binary assets stored as base64 (.b64) in this repo.
foreach ($f in @("pipbar-logo.png","crates/shell/res/smooth.ico","crates/shell/res/pipbar-logo-64.bgra")) {
  if (-not (Test-Path $f)) { [IO.File]::WriteAllBytes($f, [Convert]::FromBase64String((Get-Content "$f.b64" -Raw))) }
}
