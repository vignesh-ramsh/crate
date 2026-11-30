<?php
// Live test: CRATE_URL=http://127.0.0.1:8088 CRATE_KEY=... php test.php
// (server in delivery = "direct" mode, or behind nginx, with public_base_url == CRATE_URL)
require __DIR__ . '/CrateClient.php';

$url = getenv('CRATE_URL'); $key = getenv('CRATE_KEY');
if (!$url || !$key) { echo "SKIPPED: set CRATE_URL and CRATE_KEY\n"; exit(0); }
function check(bool $ok, string $what): void { if (!$ok) { fwrite(STDERR, "FAIL: $what\n"); exit(1); } }
function fetch(string $u, string $ua = 'php-test'): array {
    $ch = curl_init($u); curl_setopt_array($ch, [CURLOPT_RETURNTRANSFER => true, CURLOPT_USERAGENT => $ua]);
    $b = curl_exec($ch); $s = curl_getinfo($ch, CURLINFO_RESPONSE_CODE); curl_close($ch); return [$s, $b];
}
$c = new CrateClient($url, $key);
$tag = bin2hex(random_bytes(4));
$tmp = sys_get_temp_dir() . "/crate-php-$tag.pdf";
file_put_contents($tmp, 'hello payslip');
$created = [];
try {
    $myId = "/private/files/$tag/slip one.pdf";
    $f = $c->upload("clienttest/$tag", $tmp, id: $myId, filename: 'slip.pdf');
    $created[] = $f['file_id'];
    check([$f['foreign_id'], $f['status'], $f['size']] === [$myId, 'active', 13], 'upload with own id');
    check($c->info($myId)['file_id'] === $f['file_id'], 'info by own id');

    $l = $c->createLink($myId, ttlSecs: 60, oneTime: true);
    check($l['permanent'] === false && $l['one_time'] === true && $l['foreign_id'] === $myId, 'temporary link');
    check($c->status($l['url'])['claimed'] === false, 'status by URL');
    [$s, $b] = fetch($l['url'], 'a'); check($s === 200 && $b === 'hello payslip', 'download');
    check(fetch($l['url'], 'b')[0] === 404, 'one-time: first client only');
    check(fetch("$url/v1/files/{$f['file_id']}")[0] === 404, 'private file is never served by id');

    try { $c->uploadMultipart("clienttest/$tag", $tmp, id: $myId); check(false, 'duplicate id must fail'); }
    catch (CrateException $e) { check($e->status === 409, 'duplicate id -> 409'); }

    // resumable upload of a bigger file, chunked
    $big = random_bytes(2_500_000); $bigPath = sys_get_temp_dir() . "/crate-php-$tag.bin"; file_put_contents($bigPath, $big);
    $g = $c->upload("clienttest/$tag", $bigPath, private: false, chunkSize: 1_000_000);
    $created[] = $g['file_id'];
    check(hash('sha256', $big) === $g['sha256'] && $g['size'] === 2_500_000, 'chunked upload');
    check(hash('sha256', fetch($g['original_url'])[1]) === hash('sha256', $big), 'public original');
    $p = $c->createLink($g['file_id']);
    check($p['permanent'] === true && $p['expires_at'] === null, 'public file: permanent URL');
    check($c->createLink($g['file_id'], ttlSecs: 30)['permanent'] === false, 'public file with ttl: temporary');

    check(count($c->list("clienttest/$tag")['files']) === 2, 'list');
    $c->delete($myId);
    try { $c->info($myId); check(false, 'deleted file must be gone'); }
    catch (CrateException $e) { check($e->status === 404, 'info after delete -> 404'); }
    echo "php client: all checks passed\n";
} finally {
    foreach ($created as $id) { try { $c->delete($id); } catch (Throwable) {} }
    @unlink($tmp); @unlink($bigPath ?? '');
}
