param(
    [int]$Runs = 3,
    [switch]$Local,
    [switch]$Scale,
    [int]$Concurrency = 16
)

$ErrorActionPreference = "Stop"

Set-Location $PSScriptRoot
New-Item -ItemType Directory -Force -Path "results" | Out-Null

$useLocal = $Local.IsPresent -or $Scale.IsPresent
$classicLockPath = $null
try {
$invocationLockPath = Join-Path $PSScriptRoot "results\.benchmark-invocation.lock"
try {
    New-Item -ItemType Directory -Path $invocationLockPath -ErrorAction Stop | Out-Null
} catch {
    throw "another benchmark invocation owns shared results, or a stale lock exists at $invocationLockPath"
}
$classicEnvironmentNames = @("COMPOSE_FILE", "COMPOSE_DISABLE_ENV_FILE", "COMPOSE_ENV_FILES", "COMPOSE_PROFILES", "COMPOSE_PROJECT_NAME", "COMPOSE_PATH_SEPARATOR", "COMPOSE_REMOVE_ORPHANS", "COMPOSE_IGNORE_ORPHANS", "COMPOSE_CONVERT_WINDOWS_PATHS", "TARGET_URL", "TARGET_URLS", "CONCURRENCY", "TOTAL_PAGES", "ITEMS_PER_PAGE", "WORKLOAD_CHAINS", "STORE_MODE", "SCALE_MODE", "SOAK_MODE", "REALISTIC_MODE", "KUMO_VERSION")
$classicEnvironmentSnapshot = @{}
if (-not $Scale) {
    foreach ($name in $classicEnvironmentNames) {
        $classicEnvironmentSnapshot[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
    }
    if ($Runs -lt 1) {
        throw "classic benchmark Runs must be positive"
    }
    if ($Concurrency -lt 1) {
        throw "classic benchmark concurrency must be positive"
    }
    if ($env:CONCURRENCY -and $env:CONCURRENCY -ne "16") {
        throw "CONCURRENCY environment overrides are unsupported; use -Concurrency"
    }
    if ($env:TARGET_URL -or $env:TARGET_URLS) {
        throw "TARGET_URL and TARGET_URLS environment overrides are unsupported for classic benchmarks"
    }

    $itemsPerPage = 20
    if ($env:ITEMS_PER_PAGE) {
        $parsedItemsPerPage = 0
        if (-not [int]::TryParse($env:ITEMS_PER_PAGE, [ref]$parsedItemsPerPage) -or $parsedItemsPerPage -lt 1) {
            throw "ITEMS_PER_PAGE must be a positive integer"
        }
        $itemsPerPage = $parsedItemsPerPage
    }
    if (-not $useLocal -and $itemsPerPage -ne 20) {
        throw "ITEMS_PER_PAGE overrides are supported only with -Local; the real fixture expects 20 items/page"
    }
    if ($env:TOTAL_PAGES -and $env:TOTAL_PAGES -ne "50") {
        throw "TOTAL_PAGES environment overrides are unsupported for the fixed classic catalogue"
    }
    if ($env:WORKLOAD_CHAINS -and $env:WORKLOAD_CHAINS -ne "100") {
        throw "WORKLOAD_CHAINS environment overrides are unsupported for classic benchmarks"
    }
    if ($env:STORE_MODE -and $env:STORE_MODE -ne "jsonl") {
        throw "STORE_MODE must be unset or jsonl for classic benchmarks"
    }
    foreach ($modeName in @("SCALE_MODE", "SOAK_MODE", "REALISTIC_MODE")) {
        if ([Environment]::GetEnvironmentVariable($modeName) -eq "true") {
            throw "$modeName environment overrides are unsupported for classic benchmarks"
        }
    }
    foreach ($overrideName in @("compose.override.yaml", "compose.override.yml", "docker-compose.override.yaml", "docker-compose.override.yml")) {
        if (Test-Path -LiteralPath (Join-Path $PSScriptRoot $overrideName)) {
            throw "classic benchmarks do not support Compose override file $overrideName"
        }
    }
    $env:COMPOSE_FILE = Join-Path $PSScriptRoot "docker-compose.yml"
    $env:COMPOSE_DISABLE_ENV_FILE = "1"
    $env:COMPOSE_ENV_FILES = ""
    $env:COMPOSE_PROFILES = ""
    $checkoutHash = [BitConverter]::ToString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($PSScriptRoot))).Replace("-", "").Substring(0, 12).ToLowerInvariant()
    $env:COMPOSE_PROJECT_NAME = "kumo-bench-$checkoutHash"
    $env:COMPOSE_PATH_SEPARATOR = ";"
    $env:COMPOSE_REMOVE_ORPHANS = "0"
    $env:COMPOSE_IGNORE_ORPHANS = "0"
    $env:COMPOSE_CONVERT_WINDOWS_PATHS = "0"
    $env:TARGET_URLS = ""
    $env:TARGET_URL = if ($useLocal) { "http://mockserver/catalogue/page-1.html" } else { "https://books.toscrape.com/catalogue/page-1.html" }
    $env:CONCURRENCY = "$Concurrency"
    $env:TOTAL_PAGES = "50"
    $env:ITEMS_PER_PAGE = "$itemsPerPage"
    $env:WORKLOAD_CHAINS = "100"
    $env:STORE_MODE = "jsonl"
    $env:SCALE_MODE = "false"
    $env:SOAK_MODE = "false"
    $env:REALISTIC_MODE = "false"
    $expectedPages = 50
    $expectedItems = [long]$expectedPages * [long]$itemsPerPage
    $aggregatePath = if ($useLocal) { "results\latest_local.json" } else { "results\latest.json" }
    $classicLockPath = Join-Path $PSScriptRoot "results\.classic-standard.lock"
    try {
        New-Item -ItemType Directory -Path $classicLockPath -ErrorAction Stop | Out-Null
    } catch {
        throw "another classic benchmark invocation owns results, or a stale lock exists at $classicLockPath"
    }
}

if (-not $Scale) {
    Remove-Item -LiteralPath $aggregatePath,"$aggregatePath.tmp" -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $aggregatePath) {
        throw "could not remove the stale aggregate $aggregatePath"
    }
}

$script:ClassicSamples = @{ kumo = @(); scrapy = @(); colly = @() }

$manifest = Get-Content "..\Cargo.toml"
$versionLine = $manifest | Where-Object { $_ -match '^version\s*=' } | Select-Object -First 1
if ($versionLine -match '"([^"]+)"') {
    $env:KUMO_VERSION = $Matches[1]
} else {
    $env:KUMO_VERSION = "unknown"
}

function Invoke-BenchmarkService {
    param(
        [string]$Service,
        [int]$Run
    )

    Write-Host "    $Service run $Run/$Runs"
    $ownedPaths = @(
        "results\$($Service).jsonl",
        "results\$($Service)_stats.json",
        "results\$($Service)_run$($Run)_stats.json",
        "results\$($Service)_run$($Run).jsonl"
    )
    Remove-Item -LiteralPath $ownedPaths -Force -ErrorAction SilentlyContinue
    foreach ($outputPath in @("results\$($Service).jsonl", "results\$($Service)_stats.json")) {
        if (Test-Path -LiteralPath $outputPath) {
            throw "could not isolate the owned output path $outputPath before run $Run"
        }
    }
    docker compose run --rm $Service
    if ($LASTEXITCODE -ne 0) {
        throw "$Service benchmark run $Run failed with exit code $LASTEXITCODE"
    }
    foreach ($outputPath in @("results\$($Service).jsonl", "results\$($Service)_stats.json")) {
        if (-not (Test-Path -LiteralPath $outputPath -PathType Leaf) -or (Get-Item -LiteralPath $outputPath).Length -eq 0) {
            throw "$Service benchmark run $Run did not produce fresh non-empty output at $outputPath"
        }
    }
    Copy-Item -Force "results\$($Service)_stats.json" "results\$($Service)_run$($Run)_stats.json"
    Copy-Item -Force "results\$($Service).jsonl" "results\$($Service)_run$($Run).jsonl"
    $sample = Test-ClassicSample -Service $Service -Run $Run -ExpectedPages $expectedPages -ExpectedItems $expectedItems -ExpectedConcurrency $Concurrency -Local $useLocal
    $previousSamples = @($script:ClassicSamples[$Service])
    if ($previousSamples.Count -gt 0) {
        $previousStats = $previousSamples[0].Stats
        if ($sample.Stats.concurrency -ne $previousStats.concurrency) {
            throw "$Service run $Run actual concurrency differs from earlier samples"
        }
        $previousVersions = $previousStats.versions | ConvertTo-Json -Depth 16 -Compress
        $currentVersions = $sample.Stats.versions | ConvertTo-Json -Depth 16 -Compress
        if ($currentVersions -cne $previousVersions) {
            throw "$Service run $Run version metadata differs from earlier samples"
        }
        foreach ($metricName in @("timings", "extraction_operations")) {
            if ($sample.OptionalSchemas[$metricName] -cne $previousSamples[0].OptionalSchemas[$metricName]) {
                throw "$Service run $Run optional metric presence or schema differs from earlier samples"
            }
        }
    }
    $script:ClassicSamples[$Service] = @($previousSamples) + @($sample)
}

function Test-ClassicSample {
    param(
        [string]$Service,
        [int]$Run,
        [int]$ExpectedPages,
        [long]$ExpectedItems,
        [int]$ExpectedConcurrency,
        [bool]$Local
    )

    $statsPath = "results\$($Service)_run$($Run)_stats.json"
    $jsonlPath = "results\$($Service)_run$($Run).jsonl"
    try {
        $stats = Get-Content -LiteralPath $statsPath -Raw | ConvertFrom-Json -ErrorAction Stop
    } catch {
        throw "$Service run $Run stats are missing or invalid: $($_.Exception.Message)"
    }
    foreach ($key in @("framework", "elapsed_s", "items", "pages", "errors", "retries", "retry_exhausted", "peak_rss_kb", "concurrency", "versions")) {
        if ($null -eq $stats.PSObject.Properties[$key]) {
            throw "$Service run $Run stats do not match the required schema (missing $key)"
        }
    }
    if ($stats.framework -ne $Service) {
        throw "$Service run $Run reports framework '$($stats.framework)'"
    }
    foreach ($key in @("elapsed_s", "items", "pages", "errors", "retries", "retry_exhausted", "peak_rss_kb", "concurrency")) {
        $value = $stats.$key
        if ($value -isnot [ValueType] -or $value -is [bool]) {
            throw "$Service run $Run $key must be numeric"
        }
        $number = [double]$value
        if ([double]::IsNaN($number) -or [double]::IsInfinity($number)) {
            throw "$Service run $Run $key must be finite"
        }
    }
    foreach ($key in @("items", "pages", "errors", "retries", "retry_exhausted", "peak_rss_kb", "concurrency")) {
        if ([double]$stats.$key -ne [math]::Truncate([double]$stats.$key)) {
            throw "$Service run $Run $key must be an integer"
        }
    }
    if ([double]$stats.elapsed_s -le 0) {
        throw "$Service run $Run elapsed_s must be positive"
    }
    if ([double]$stats.pages -ne $ExpectedPages -or [double]$stats.items -ne $ExpectedItems) {
        throw "$Service run $Run reported $($stats.pages) pages and $($stats.items) items; expected $ExpectedPages pages and $ExpectedItems items"
    }
    foreach ($key in @("errors", "retries", "retry_exhausted", "peak_rss_kb")) {
        if ([double]$stats.$key -lt 0) {
            throw "$Service run $Run $key must be non-negative"
        }
    }
    if ([double]$stats.concurrency -le 0 -or [double]$stats.concurrency -ne $ExpectedConcurrency) {
        throw "$Service run $Run concurrency must equal configured concurrency $ExpectedConcurrency"
    }
    if ([double]$stats.errors -ne 0 -or [double]$stats.retries -ne 0 -or [double]$stats.retry_exhausted -ne 0) {
        throw "$Service run $Run has non-zero error or retry counters"
    }
    foreach ($key in @("language", "framework")) {
        if ($null -eq $stats.versions.PSObject.Properties[$key] -or [string]::IsNullOrWhiteSpace([string]$stats.versions.$key)) {
            throw "$Service run $Run versions do not match the required schema"
        }
    }

    $optionalSchemas = @{}
    foreach ($metricMapName in @("timings", "extraction_operations")) {
        $metricProperty = $stats.PSObject.Properties[$metricMapName]
        if ($null -eq $metricProperty) {
            $optionalSchemas[$metricMapName] = $null
            continue
        }
        $metricMap = $stats.$metricMapName
        if ($null -eq $metricMap -or $metricMap -is [array] -or $metricMap -is [ValueType] -or $metricMap -is [string]) {
            throw "$Service run $Run $metricMapName must be an object when present"
        }
        $metricNames = @($metricMap.PSObject.Properties.Name | Sort-Object)
        foreach ($metricName in $metricNames) {
            $metricValue = $metricMap.$metricName
            if ($metricValue -isnot [ValueType] -or $metricValue -is [bool]) {
                throw "$Service run $Run $metricMapName.$metricName must be numeric"
            }
            $metricNumber = [double]$metricValue
            if ([double]::IsNaN($metricNumber) -or [double]::IsInfinity($metricNumber) -or $metricNumber -lt 0) {
                throw "$Service run $Run $metricMapName.$metricName must be finite and non-negative"
            }
            if ($metricMapName -eq "extraction_operations" -and ($metricNumber -ne [math]::Truncate($metricNumber))) {
                throw "$Service run $Run $metricMapName.$metricName must be an integer"
            }
        }
        $optionalSchemas[$metricMapName] = $metricNames -join [char]31
    }

    $titles = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $expectedTitles = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    if ($Local) {
        for ($item = 1; $item -le $ExpectedItems; $item++) {
            [void]$expectedTitles.Add("Book Title $item")
        }
    }
    $rowCount = 0
    foreach ($line in Get-Content -LiteralPath $jsonlPath) {
        $rowCount++
        if ([string]::IsNullOrWhiteSpace($line)) {
            throw "$Service run $Run JSONL line $rowCount is blank"
        }
        try {
            $row = ConvertFrom-Json -InputObject $line -ErrorAction Stop
        } catch {
            throw "$Service run $Run JSONL line $rowCount is invalid: $($_.Exception.Message)"
        }
        $properties = @($row.PSObject.Properties.Name | Sort-Object)
        if ($properties.Count -ne 2 -or $properties[0] -ne "price" -or $properties[1] -ne "title") {
            throw "$Service run $Run JSONL line $rowCount has an invalid row schema"
        }
        if ($row.title -isnot [string] -or [string]::IsNullOrWhiteSpace($row.title) -or $row.price -isnot [string] -or [string]::IsNullOrWhiteSpace($row.price)) {
            throw "$Service run $Run JSONL line $rowCount has empty or non-string fields"
        }
        if ($Local -and (-not $titles.Add($row.title) -or -not $expectedTitles.Contains($row.title))) {
            throw "$Service run $Run local fixture contains duplicate or unexpected titles"
        }
    }
    if ($rowCount -ne $ExpectedItems) {
        throw "$Service run $Run JSONL has $rowCount rows, expected $ExpectedItems"
    }
    if ($Local -and $titles.Count -ne $ExpectedItems) {
        throw "$Service run $Run local fixture is missing unique catalogue titles"
    }
    return [pscustomobject]@{ Stats = $stats; OptionalSchemas = $optionalSchemas }
}

function Get-Median {
    param([double[]]$Values)

    if ($Values.Count -eq 0) {
        throw "cannot calculate a median from an empty metric set"
    }

    $sorted = $Values | Sort-Object
    $mid = [int][math]::Floor($sorted.Count / 2.0)
    if ($sorted.Count % 2 -eq 1) {
        return [double]$sorted[$mid]
    }

    return ([double]$sorted[$mid - 1] + [double]$sorted[$mid]) / 2
}

function Write-MedianResults {
    param(
        [string[]]$Services,
        [string]$OutputPath
    )

    $rows = @()
    foreach ($service in $Services) {
        $samples = @($script:ClassicSamples[$service])
        if ($samples.Count -ne $Runs) {
            throw "$service has $($samples.Count) validated samples; expected exactly $Runs"
        }
        $stats = @($samples | ForEach-Object { $_.Stats })

        $elapsed = Get-Median ([double[]]($stats | ForEach-Object { [double]$_.elapsed_s }))
        $rssKb = Get-Median ([double[]]($stats | ForEach-Object { [double]$_.peak_rss_kb }))
        $items = [int](Get-Median ([double[]]($stats | ForEach-Object { [double]$_.items })))
        $pages = [int](Get-Median ([double[]]($stats | ForEach-Object { [double]$_.pages })))
        $itemsPerSecond = [math]::Round($items / $elapsed, 1)
        $versions = $stats[0].versions
        $timings = [ordered]@{}
        $timingNames = @($stats[0].timings.PSObject.Properties.Name | Sort-Object)
        foreach ($timingName in $timingNames) {
            $values = [double[]]($stats |
                ForEach-Object { [double]$_.timings.$timingName })
            $timings[$timingName] = Get-Median $values
        }

        $row = [ordered]@{
            framework = $service
            items = $items
            pages = $pages
            elapsed_s = [math]::Round($elapsed, 3)
            items_per_s = $itemsPerSecond
            peak_rss_mb = [math]::Round($rssKb / 1024, 1)
            concurrency = $stats[0].concurrency
            versions = $versions
        }
        if ($timings.Count -gt 0) {
            $row.timings = $timings
        }
        $rows += [pscustomobject]$row
    }

    Write-Host ""
    Write-Host "=== Benchmark Results (median of $Runs runs) ==="
    $rows | Format-Table framework, items, pages, elapsed_s, items_per_s, peak_rss_mb -AutoSize
    $temporaryPath = "$OutputPath.tmp"
    $rows | ConvertTo-Json -Depth 8 | Set-Content -Encoding UTF8 $temporaryPath
    Move-Item -LiteralPath $temporaryPath -Destination $OutputPath -Force
    Write-Host "Results saved to $OutputPath"
}

Write-Host "==> Building images..."
Write-Host "    KUMO_VERSION=$env:KUMO_VERSION"
docker compose build
if (-not $Scale -and $LASTEXITCODE -ne 0) {
    throw "Docker Compose image build failed with exit code $LASTEXITCODE; classic samples were not started"
}

if ($useLocal) {
    Write-Host ""
    Write-Host "==> Starting mock server..."
    docker compose up -d mockserver
    if (-not $Scale -and $LASTEXITCODE -ne 0) {
        throw "Docker Compose mock-server startup failed with exit code $LASTEXITCODE; classic samples were not started"
    }
    $env:TARGET_URL = "http://mockserver/catalogue/page-1.html"
    Write-Host "    TARGET_URL=$env:TARGET_URL"
}

$env:CONCURRENCY = "$Concurrency"
Write-Host "    CONCURRENCY=$env:CONCURRENCY"

if ($Scale) {
    New-Item -ItemType Directory -Force -Path "results\scale" | Out-Null
    foreach ($level in @(16, 32, 64, 128)) {
        Write-Host ""
        Write-Host "--- concurrency=$level ---"
        $env:CONCURRENCY = "$level"
        foreach ($service in @("kumo", "scrapy", "colly")) {
            Write-Host "    $service @ concurrency=$level"
            docker compose run --rm $service
            if ($LASTEXITCODE -ne 0) {
                throw "$service benchmark failed at concurrency=$level with exit code $LASTEXITCODE"
            }
            Copy-Item -Force "results\$($service)_stats.json" "results\scale\$($service)_c$($level)_stats.json"
        }
    }

    docker compose stop mockserver | Out-Null
    Write-Host ""
    Write-Host "Scaling results saved to results\scale"
    exit 0
}

foreach ($service in @("kumo", "scrapy", "colly")) {
    Write-Host ""
    Write-Host "==> Running $service ($Runs runs)..."
    foreach ($i in 1..$Runs) {
        Invoke-BenchmarkService -Service $service -Run $i
    }
}

if ($useLocal) {
    docker compose stop mockserver | Out-Null
}

$suffix = if ($useLocal) { "_local" } else { "" }
Write-MedianResults -Services @("kumo", "scrapy", "colly") -OutputPath "results\latest$($suffix).json"
} finally {
    if ($classicLockPath -and (Test-Path -LiteralPath $classicLockPath -PathType Container)) {
        Remove-Item -LiteralPath $classicLockPath -Force -ErrorAction SilentlyContinue
    }
    if (-not $Scale) {
        foreach ($name in $classicEnvironmentNames) {
            [Environment]::SetEnvironmentVariable($name, $classicEnvironmentSnapshot[$name], "Process")
        }
    }
    if (Test-Path -LiteralPath $invocationLockPath -PathType Container) { Remove-Item -LiteralPath $invocationLockPath -Force -ErrorAction SilentlyContinue }
}
