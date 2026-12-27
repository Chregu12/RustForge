<?php

require $argv[1];

use Pusher\PusherCrypto;

$master = PusherCrypto::parse_master_key($argv[2]);
$channel = $argv[3];
$crypto = new PusherCrypto($master);
$event = $crypto->decrypt_event((object) [
    'channel' => $channel,
    'data' => stream_get_contents(STDIN),
]);
echo json_encode([
    'decoded' => json_decode($event->data, true, 512, JSON_THROW_ON_ERROR),
    'shared_secret' => base64_encode($crypto->generate_shared_secret($channel)),
    'encrypted' => json_decode($crypto->encrypt_payload($channel, '{"via":"php"}'), true, 512, JSON_THROW_ON_ERROR),
], JSON_THROW_ON_ERROR);
