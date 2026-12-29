local expiry = KEYS[1]
local rooms = KEYS[2]
local topic = KEYS[3]
local sockets = KEYS[4]
local sequence = KEYS[5]
local prefix = ARGV[1]
local channel = ARGV[2]
local operation = ARGV[3]
local time = redis.call('TIME')
local now = time[1] * 1000 + math.floor(time[2] / 1000)

local function records(name)
    return prefix .. 'members:' .. name
end

local function deadlines(name)
    return prefix .. 'deadlines:' .. name
end

local function users(name)
    return prefix .. 'users:' .. name
end

local function notice(name, event, member, except)
    redis.call('INCR', sequence)
    redis.call('PUBLISH', topic, cjson.encode({
        channel = name,
        event = event,
        data = cjson.encode(member),
        except = except,
        sequence = redis.call('GET', sequence),
    }))
end

local function update_room(name)
    local newest = redis.call('ZREVRANGE', deadlines(name), 0, 0, 'WITHSCORES')
    if #newest == 0 then
        redis.call('ZREM', rooms, name)
    else
        redis.call('ZADD', rooms, newest[2], name)
    end
end

local function remove(name, id)
    local member = redis.call('HGET', records(name), id)
    redis.call('ZREM', expiry, name .. '!' .. id)
    redis.call('ZREM', deadlines(name), id)
    redis.call('HDEL', records(name), id)
    if member and member ~= '' then
        local user = cjson.decode(member).user_id
        local count = redis.call('HINCRBY', users(name), user, -1)
        if count <= 0 then
            redis.call('HDEL', users(name), user)
            notice(name, 'pusher_internal:member_removed', { user_id = user }, nil)
        end
    end
    update_room(name)
end

local function parse_key(entry)
    local split = string.find(entry, '!', 1, true)
    return string.sub(entry, 1, split - 1), string.sub(entry, split + 1)
end

local function extend(name, id, until_ms)
    redis.call('ZADD', expiry, until_ms, name .. '!' .. id)
    redis.call('ZADD', deadlines(name), until_ms, id)
    redis.call('ZADD', rooms, 'GT', until_ms, name)
end

if operation == 'publish' then
    for index = 4, #ARGV do
        local event = cjson.decode(ARGV[index])
        redis.call('INCR', sequence)
        event.sequence = redis.call('GET', sequence)
        redis.call('PUBLISH', topic, cjson.encode(event))
    end
    return
end

if operation == 'socket_add' then
    if redis.call('ZCOUNT', sockets, '(' .. now, '+inf') >= tonumber(ARGV[6]) then
        return 0
    end
    redis.call('ZADD', sockets, now + tonumber(ARGV[4]), ARGV[5])
    return 1
end

if operation == 'socket_renew' then
    local expiry_at = now + tonumber(ARGV[4])
    local missing = {}
    for index = 5, #ARGV do
        local id = ARGV[index]
        local current = tonumber(redis.call('ZSCORE', sockets, id)) or 0
        if current <= now then
            table.insert(missing, id)
        else
            redis.call('ZADD', sockets, expiry_at, id)
        end
    end
    return missing
end

if operation == 'socket_remove' then
    redis.call('ZREM', sockets, ARGV[4])
    return
end

if operation == 'socket_count' then
    return redis.call('ZCOUNT', sockets, '(' .. now, '+inf')
end

if operation == 'reap' then
    redis.call('ZREMRANGEBYSCORE', sockets, '-inf', now)
    local expired = redis.call('ZRANGEBYSCORE', expiry, '-inf', now, 'LIMIT', 0, 256)
    for _, entry in ipairs(expired) do
        local name, id = parse_key(entry)
        remove(name, id)
    end
    return
end

if operation == 'renew' then
    local until_ms = now + tonumber(ARGV[4])
    local missing = {}
    for index = 5, #ARGV do
        local entry = ARGV[index]
        local current = tonumber(redis.call('ZSCORE', expiry, entry)) or 0
        if current <= now then
            table.insert(missing, entry)
        else
            local name, id = parse_key(entry)
            extend(name, id, until_ms)
        end
    end
    return missing
end

for _, id in ipairs(redis.call('ZRANGEBYSCORE', deadlines(channel), '-inf', now)) do
    remove(channel, id)
end

if operation == 'leave' then
    remove(channel, ARGV[4])
    return
end

if operation == 'join' then
    local id = ARGV[4]
    local member = ARGV[5]
    if redis.call('HEXISTS', records(channel), id) == 0 then
        if redis.call('HLEN', records(channel)) >= tonumber(ARGV[8]) then
            return false
        end
        if member ~= '' then
            local user = cjson.decode(member)
            if redis.call('HEXISTS', users(channel), user.user_id) == 0
                and redis.call('HLEN', users(channel)) >= tonumber(ARGV[7])
            then
                return false
            end
            if redis.call('HINCRBY', users(channel), user.user_id, 1) == 1 then
                notice(channel, 'pusher_internal:member_added', user, id)
            end
        end
        redis.call('HSET', records(channel), id, member)
    end
    extend(channel, id, now + tonumber(ARGV[6]))
    return { redis.call('GET', sequence) or '0', redis.call('HGETALL', records(channel)) }
end

return redis.call('HGETALL', records(channel))
