<?php
// Minimal crate-vault client for PHP 8+ (needs the curl and json extensions).
// Run it on your SERVER: the API key must never reach a browser.
//
// Every $id argument is the file id (a UUIDv4) or the id you gave at upload; it is percent-encoded
// for you, so ids with slashes, spaces or Unicode work.

final class CrateException extends RuntimeException
{
    public function __construct(public readonly int $status, string $message)
    {
        parent::__construct("crate-vault $status: $message", $status);
    }
}

final class CrateClient
{
    private const TUS = 'Tus-Resumable: 1.0.0';

    public function __construct(private string $baseUrl, private string $apiKey, private int $timeout = 30)
    {
        $this->baseUrl = rtrim($baseUrl, '/');
    }

    /** @return array{0:int,1:array<string,string>,2:string} status, lower-cased response headers, body */
    private function raw(string $method, string $path, array $headers = [], array|string|null $body = null, int $timeout = 0): array
    {
        $ch = curl_init(str_starts_with($path, 'http') ? $path : $this->baseUrl . $path);
        $resp = [];
        curl_setopt_array($ch, [
            CURLOPT_CUSTOMREQUEST => $method,
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_TIMEOUT => $timeout ?: $this->timeout,
            CURLOPT_HTTPHEADER => array_merge(["Authorization: Bearer {$this->apiKey}"], $headers),
            CURLOPT_HEADERFUNCTION => function ($ch, $line) use (&$resp) {
                if (str_contains($line, ':')) {
                    [$k, $v] = explode(':', $line, 2);
                    $resp[strtolower(trim($k))] = trim($v);
                }
                return strlen($line);
            },
        ]);
        if ($method === 'HEAD') {
            curl_setopt($ch, CURLOPT_NOBODY, true);
        }
        if ($body !== null) {
            curl_setopt($ch, CURLOPT_POSTFIELDS, $body);
        }
        $out = curl_exec($ch);
        if ($out === false) {
            $err = curl_error($ch);
            curl_close($ch);
            throw new CrateException(0, $err);          // network problem
        }
        $status = curl_getinfo($ch, CURLINFO_RESPONSE_CODE);
        curl_close($ch);
        return [$status, $resp, (string) $out];
    }

    /** @return array<string,mixed>|null */
    private function call(string $method, string $path, array|string|null $body = null, bool $json = false): ?array
    {
        $headers = [];
        if ($json) {
            $headers[] = 'Content-Type: application/json';
            $body = json_encode($body ?: new stdClass());
        }
        [$status, , $raw] = $this->raw($method, $path, $headers, $body);
        $data = $raw === '' ? null : json_decode($raw, true);
        if ($status >= 400) {
            throw new CrateException($status, $data['error'] ?? 'request failed');
        }
        return $data;
    }

    private static function enc(string $v): string
    {
        return rawurlencode($v);
    }

    /**
     * Resumable (chunked) upload, the default way to store a file. $file is a path.
     * With $id: an interrupted earlier attempt is continued; an identical finished one is returned;
     * different content under the same id throws CrateException(409).
     */
    public function upload(string $path, string $file, ?string $id = null, bool $private = true, ?string $filename = null,
                           ?string $contentType = null, int $chunkSize = 8 * 1024 * 1024, int $maxRetries = 5): array
    {
        $size = filesize($file);
        $sha = hash_file('sha256', $file);
        $md = ['path' => $path, 'private' => $private ? '1' : '0', 'filename' => $filename ?? basename($file),
               'filetype' => $contentType ?? (mime_content_type($file) ?: 'application/octet-stream'), 'sha256' => $sha];
        if ($id !== null && $id !== '') {
            $md['id'] = $id;
        }
        $metadata = implode(',', array_map(fn($k, $v) => "$k " . base64_encode($v), array_keys($md), $md));

        [$status, , $raw] = $this->raw('POST', '/v1/files', [self::TUS, "Upload-Length: $size", "Upload-Metadata: $metadata"]);
        if ($status === 409 && $id) {
            return $this->continueUpload($id, $file, $size, $sha, $chunkSize, $maxRetries);
        }
        $created = json_decode($raw, true) ?: [];
        if ($status !== 201) {
            throw new CrateException($status, $created['error'] ?? 'upload failed');
        }
        if ($size === 0) {
            return $this->info($created['file_id']);
        }
        return $this->sendChunks($created['file_id'], $file, 0, $size, $chunkSize, $maxRetries);
    }

    private function continueUpload(string $id, string $file, int $size, string $sha, int $chunkSize, int $maxRetries): array
    {
        [$status, $h] = $this->raw('HEAD', '/v1/files/upload/' . self::enc($id), [self::TUS]);
        if ($status === 404) {
            throw new CrateException(409, 'a file with this id already exists');
        }
        if ($status !== 200) {
            throw new CrateException($status, 'cannot resume');
        }
        $fileId = $h['crate-file-id'];
        $offset = (int) $h['upload-offset'];
        if ($offset === (int) $h['upload-length']) {
            $existing = $this->info($fileId);
            if ($existing['sha256'] === $sha) {
                return $existing;
            }
            throw new CrateException(409, 'a file with this id already exists with different content');
        }
        if ((int) $h['upload-length'] !== $size) {
            throw new CrateException(409, 'an unfinished upload with this id has a different size');
        }
        return $this->sendChunks($fileId, $file, $offset, $size, $chunkSize, $maxRetries);
    }

    private function sendChunks(string $fileId, string $file, int $offset, int $size, int $chunkSize, int $maxRetries): array
    {
        $url = "/v1/files/upload/$fileId";
        $fh = fopen($file, 'rb');
        $failures = 0;
        try {
            while (true) {
                fseek($fh, $offset);
                try {
                    [$status, $h, $raw] = $this->raw('PATCH', $url,
                        [self::TUS, "Upload-Offset: $offset", 'Content-Type: application/offset+octet-stream'],
                        (string) fread($fh, $chunkSize), $this->timeout * 4);
                    if ($status === 409 && str_contains($raw, 'Upload-Offset mismatch')) {
                        throw new CrateException(0, 'offset mismatch');       // out of sync: ask the server
                    }
                    if ($status !== 204) {
                        throw new CrateException($status, (json_decode($raw, true)['error'] ?? 'upload failed'));
                    }
                    $offset = (int) $h['upload-offset'];
                    $failures = 0;
                    if (isset($h['crate-file-id'])) {
                        return $this->info($fileId);
                    }
                } catch (CrateException $e) {
                    if ($e->status !== 0 || ++$failures > $maxRetries) {
                        throw $e;
                    }
                    sleep(min(2 ** $failures, 15));
                    [$st, $h] = $this->raw('HEAD', $url, [self::TUS]);
                    if ($st !== 200) {
                        throw new CrateException($st, 'cannot resume');
                    }
                    $offset = (int) $h['upload-offset'];
                    if ($offset === $size && !isset($h['upload-expires'])) {
                        return $this->info($fileId);
                    }
                }
            }
        } finally {
            fclose($fh);
        }
    }

    /** One-request upload (not resumable): fine for small files. */
    public function uploadMultipart(string $path, string $file, ?string $id = null, bool $private = true, ?string $filename = null): array
    {
        $cf = new CURLFile($file, mime_content_type($file) ?: 'application/octet-stream', $filename ?? basename($file));
        $fields = ['path' => $path, 'private' => $private ? '1' : '0', 'file' => $cf];
        if ($id !== null && $id !== '') {
            $fields['id'] = $id;
        }
        return $this->call('POST', '/v1/files', $fields);
    }

    public function info(string $id): array { return $this->call('GET', '/v1/files/info/' . self::enc($id)); }

    /** Soft delete: gone at once; the server removes the bytes after its retention period. */
    public function delete(string $id): void { $this->call('DELETE', '/v1/files/' . self::enc($id)); }

    public function regenerateThumbnails(string $id): array { return $this->call('POST', '/v1/files/thumbnails/' . self::enc($id)); }

    /** One page: ['path', 'folders' => [[name, path]], 'files' => [...], 'next_cursor'] */
    public function list(string $path = '', ?bool $private = null, ?int $limit = null, ?string $cursor = null,
                         bool $thumbs = false, ?string $size = null, ?int $ttlSecs = null): array
    {
        $q = array_filter(['path' => $path, 'private' => $private === null ? null : ($private ? '1' : '0'), 'limit' => $limit,
                           'cursor' => $cursor, 'thumbs' => $thumbs ? 'true' : null, 'size' => $size, 'ttl_secs' => $ttlSecs],
                          fn($v) => $v !== null);
        return $this->call('GET', '/v1/files/list?' . http_build_query($q, '', '&', PHP_QUERY_RFC3986));
    }

    /**
     * A URL for the file. Private files get a temporary link; a public file gets its permanent URL unless
     * you pass $ttlSecs or $oneTime. Images/videos give a thumbnail unless $original is true.
     */
    public function createLink(string $id, ?int $ttlSecs = null, ?bool $oneTime = null, bool $original = false,
                               ?string $size = null, ?string $disposition = null): array
    {
        $body = array_filter(['ttl_secs' => $ttlSecs, 'one_time' => $oneTime, 'size' => $size, 'disposition' => $disposition,
                              'original' => $original ?: null], fn($v) => $v !== null);
        return $this->call('POST', '/v1/files/link/' . self::enc($id), $body, json: true);
    }

    public function revoke(string $tokenOrUrl): void { $this->call('DELETE', '/v1/files/revoke/' . self::enc($tokenOrUrl)); }

    /** Look at a link without using it up. */
    public function status(string $tokenOrUrl): array { return $this->call('GET', '/v1/files/status/' . self::enc($tokenOrUrl)); }
}
