local destination, index, owners, timers, delayed =
    KEYS[1], KEYS[2], KEYS[3], KEYS[4], KEYS[5]
local payload, score, index_ttl, mode, field, id, duration, index_prefix =
    ARGV[1], ARGV[2], ARGV[3], ARGV[4], ARGV[5], ARGV[6], ARGV[7], ARGV[8]
local destination_type = score == '' and 'list' or 'zset'
for i, expected in ipairs({destination_type, 'string', 'hash', 'zset', 'zset'}) do
    local actual = redis.call('TYPE', KEYS[i]).ok
    if actual ~= 'none' and actual ~= expected then
        return redis.error_reply('Invalid queue enqueue state')
    end
end
local time = redis.call('TIME')
local now = tonumber(time[1]) + tonumber(time[2]) / 1000000
local owner = redis.call('HGET', owners, field)
if mode == 'unique' and owner then
    local until_at = tonumber(redis.call('ZSCORE', timers, field)) or 0
    if until_at > now then
        return owner
    end
elseif owner == id then
    return id
end

-- Retire a previous delayed delivery without scanning the ready list.
-- A delivery already promoted to ready is skipped at reservation time.
local obsolete
if mode == 'debounce' and owner then
    obsolete = redis.call('GET', index_prefix .. owner)
end
if score == '' then
    redis.call('LPUSH', destination, payload)
else
    redis.call('ZADD', destination, score, payload)
end
redis.call('SET', index, payload, 'EX', index_ttl)
for _, expired in ipairs(redis.call('ZRANGEBYSCORE', timers, '-inf', now, 'LIMIT', 0, 64)) do
    redis.call('HDEL', owners, expired)
    redis.call('ZREM', timers, expired)
end
redis.call('HSET', owners, field, id)
if mode == 'unique' then
    redis.call('ZADD', timers, now + tonumber(duration), field)
elseif obsolete and redis.call('ZREM', delayed, obsolete) == 1 then
    redis.call('DEL', index_prefix .. owner)
end
return id
