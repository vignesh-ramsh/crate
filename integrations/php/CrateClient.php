<?php
// Minimal crate-vault client for PHP 8+ (needs the curl and json extensions).
// Run it on your SERVER: the API key must never reach a browser.

final class CrateException extends RuntimeException
{
    public function __construct(public readonly int $status, string $message)
    {
        parent::__construct("crate-vault $status: $message", $status);
    }
}

final class CrateClient
{
    public function __construct(private string $baseUrl, private string $apiKey, private int $timeout = 30)
    {
        $this->baseUrl = rtrim($baseUrl, '/');
    }

    /** @return array<string,mixed>|null */
    private function call(string $method, string $path, array|string|null $body = null, bool $json = false): ?array
    {
        $ch = curl_init($this->baseUrl . $path);
        $headers = ["Authorization: Bearer {$this->apiKey}"];
        if ($json) {
            $headers[] = 'Content-Type: application/json';
            $body = json_encode($body ?? new stdClass());
        }
        curl_setopt_array($ch, [
            CURLOPT_CUSTOMREQUEST => $method,
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_TIMEOUT => $this->timeout,
            CURLOPT_HTTPHEADER => $headers,
        ]);
        if ($body !== null) {
            curl_setopt($ch, CURLOPT_POSTFIELDS, $body);
        }
        $raw = curl_exec($ch);
        if ($raw === false) {
            throw new CrateException(0, curl_error($ch));
        }
        $status = curl_getinfo($ch, CURLINFO_RESPONSE_CODE);
        curl_close($ch);
        $data = $raw === '' ? null : json_decode($raw, true);
        if ($status >= 400) {
            throw new CrateException($status, $data['error'] ?? 'request failed');
        }
        return $data;
    }

    public function upload(string $path, string $file, bool $private = true, ?string $filename = null): array
    {
        $cf = new CURLFile($file, mime_content_type($file) ?: 'application/octet-stream', $filename ?? basename($file));
        return $this->call('POST', '/v1/files', ['path' => $path, 'private' => $private ? '1' : '0', 'file' => $cf]);
    }

    public function get(string $id): array { return $this->call('GET', "/v1/files/$id"); }

    public function delete(string $id): void { $this->call('DELETE', "/v1/files/$id"); }

    /** Images/videos give a thumbnail unless $original is true. */
    public function createLink(string $id, ?int $ttlSecs = null, ?bool $oneTime = null, bool $original = false,
                               ?string $size = null, ?string $disposition = null): array
    {
        $body = array_filter([
            'ttl_secs' => $ttlSecs, 'one_time' => $oneTime, 'size' => $size, 'disposition' => $disposition,
            'variant' => $original ? 'original' : null,
        ], fn($v) => $v !== null);
        return $this->call('POST', "/v1/files/$id/links", $body, json: true);
    }
}
