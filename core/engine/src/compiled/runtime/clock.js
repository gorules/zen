(function(clock, random, seconds, zoned) {
    const Native = Date, proto = Native.prototype, apply = Reflect.apply;
    const nativeOffset = proto.getTimezoneOffset, originalParse = Native.parse;
    const asTime = proto.getTime, setTime = proto.setTime;
    const wrap = (f, run) => new Proxy(f, {apply: (_, self, args) => run(self, args)});
    const pad = n => String(n).padStart(2, '0');
    const finite = Number.isFinite;
    const cycle = 146097 * 86400000;
    function local(t, zone) {
        const offset = (zone === undefined ? seconds(t) : seconds(t, zone)) * 1000;
        return {date: new Native(t + offset), offset};
    }
    function instant(ms) {
        if (!finite(ms) || Math.abs(ms)>8.64e15) return NaN;
        const early = seconds(ms - 86400000) * 1000;
        const candidate = ms - early;
        const actual = seconds(candidate) * 1000;
        if (early === actual) return candidate;
        const later = ms - actual;
        if (seconds(later) * 1000 === actual) return later;
        // A skipped interval resolves from the offset immediately before it.
        // A skipped calendar day can have no nearby valid wall time.
        const previous = candidate - 3 * 3600000;
        return seconds(previous) * 1000 === early ? candidate : NaN;
    }
    function parse(value) {
        const text = String(value);
        if (!zoned) return originalParse(text);
        if (/^\d{4}-\d\d-\d\d[T ]\d\d:\d\d(:\d\d(\.\d+)?)?$/.test(text))
            return instant(originalParse(text.replace(' ', 'T') + 'Z'));
        const t = originalParse(text);
        if (!finite(t) || /^(?:\d{4}|[+-]\d{6})(?:-\d\d(?:-\d\d)?)?$/.test(text)
            || /(?:z|[+-]\d\d:?\d\d)\s*$/i.test(text) || /\b(?:UT|UTC|GMT|[ECMP][SD]T)\b/i.test(text))
            return t;
        return instant(t - apply(nativeOffset, new Native(t), []) * 60000);
    }
    function primitive(v) {
        const scalar = x => x === null || !['object','function'].includes(typeof x);
        if (scalar(v)) return v;
        if (v instanceof Native) return apply(asTime, v, []);
        const convert = v[Symbol.toPrimitive];
        if (typeof convert === 'function') {
            const x = apply(convert,v,['default']);
            if (scalar(x)) return x;
        } else for (const key of ['valueOf','toString']) {
            const f = v[key];
            if (typeof f === 'function') {
                const x = apply(f, v, []);
                if (scalar(x)) return x;
            }
        }
        throw new TypeError('Cannot convert object to primitive value');
    }
    function build(args) {
        const nums = args.slice(0,7).map(Number);
        let year = Math.trunc(nums[0]);
        if (year >= 0 && year < 100) year += 1900;
        const adjust = Math.abs(year) > 270000 ? Math.sign(year) * 400 : 0;
        nums[0] = year - adjust;
        return instant(Native.UTC(...nums) + adjust / 400 * cycle);
    }
    const D = new Proxy(Native, {
        apply: () => new Native(clock()).toString(),
        construct: (_, args, target) => {
            let t;
            if (!args.length) t = clock();
            else if (!zoned) return Reflect.construct(Native, args, target);
            else if (args.length > 1) t = build(args);
            else {
                const value = primitive(args[0]);
                t = typeof value === 'string' ? parse(value) : +value;
            }
            return Reflect.construct(Native, [t], target);
        }
    });
    Native.now = wrap(Native.now, () => clock());
    Math.random = wrap(Math.random, () => random());
    proto.constructor = globalThis.Date = D;
    if (!zoned) return;
    function format(ms, method, options) {
        if (!finite(ms)) return "Invalid Date";
        const zone = options?.timeZone;
        const {date:d, offset} = local(ms, zone === undefined ? undefined : String(zone));
        const min = Math.round(offset / 60000);
        const hour=d.getUTCHours(), tail=pad(d.getUTCMinutes())+':'+pad(d.getUTCSeconds());
        const y = d.getUTCFullYear();
        let day, time, join;
        if (method.startsWith('toLocale')) {
            day=pad(d.getUTCMonth()+1)+'/'+pad(d.getUTCDate())+'/'+(y<0?'-':'')+String(Math.abs(y)).padStart(4,'0');
            time=pad(hour%12||12)+':'+tail+(hour<12?' AM':' PM');
            join=', ';
        } else {
            const weekday=['Sun','Mon','Tue','Wed','Thu','Fri','Sat'][d.getUTCDay()];
            const month=['Jan','Feb','Mar','Apr','May','Jun','Jul','Aug','Sep','Oct','Nov','Dec'][d.getUTCMonth()];
            const num=pad(d.getUTCDate());
            day=[String(weekday),String(month),num,(y<0?'-':'')+String(Math.abs(y)).padStart(4,'0')].join(' ');
            time=pad(hour)+':'+tail+' GMT'+(min<0?'-':'+')+pad(Math.floor(Math.abs(min)/60))+pad(Math.abs(min)%60);
            join=' ';
        }
        return method.includes('Date') ? day : method.includes('Time') ? time : day+join+time;
    }
    for (const unit of ['FullYear','Month','Date','Day','Hours','Minutes','Seconds','Milliseconds']) {
        const get='get'+unit, set='set'+unit;
        proto[get]=wrap(proto[get], self => {
            const {date}=local(apply(asTime,self,[]));
            return date['getUTC'+unit]();
        });
        if (proto[set]) proto[set]=wrap(proto[set],(self,args) => {
            const t=apply(asTime,self,[]);
            const {date}=local(t);
            let delta = 0;
            const nums=args.slice(0,proto['setUTC'+unit].length).map(Number);
            if (nums.some(n=>!finite(n))) return NaN;
            if (finite(t) && !finite(date.getTime())) return apply(setTime,self,[NaN]);
            if (unit==='FullYear') {
                delta=Math.abs(nums[0])>270000?Math.sign(nums[0])*400:0;
                nums[0]-=delta;
            }
            const ms=date['setUTC'+unit](...nums);
            return apply(setTime,self,[Math.abs(ms+delta/400*cycle)>8.64e15 ? NaN : instant(ms+delta/400*cycle)]);
        });
    }
    if (proto.getYear) proto.getYear=wrap(proto.getYear,self=>self.getFullYear()-1900);
    proto.getTimezoneOffset=wrap(proto.getTimezoneOffset,self => {
        const t=apply(asTime,self,[]);
        return finite(t) ? -seconds(t)/60 : NaN;
    });
    for (const name of ['toString','toDateString','toTimeString','toLocaleString','toLocaleDateString','toLocaleTimeString'])
        proto[name]=wrap(proto[name],(self,args)=>format(apply(asTime,self,[]),name,args[1]));
    Native.parse=wrap(originalParse,(_,args)=>parse(args[0]));
})