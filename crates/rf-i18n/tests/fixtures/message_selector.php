<?php

require $argv[1];

$selector = new Illuminate\Translation\MessageSelector();
$cases = json_decode(stream_get_contents(STDIN), true, 512, JSON_THROW_ON_ERROR);
$selected = array_map(
    static fn ($case) => $selector->choose($case[2], $case[1], $case[0]),
    $cases,
);
echo json_encode($selected, JSON_THROW_ON_ERROR);
