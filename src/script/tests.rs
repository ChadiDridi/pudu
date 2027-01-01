use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::*;

struct Params(Value);

impl Host for Params {
    fn global(&self, n: &str) -> Option<V> {
        self.0.get(n).map(V::from)
    }

    fn call(&self, _: &str, _: u32, name: &str, args: &[V]) -> Result<V, String> {
        match name {
            "twice" => Ok(V::Float(args[0].num().unwrap() * 2.0)),
            _ => Err(name.into()),
        }
    }
}

fn painless(s: &str) -> Result<Value, String> {
    let host = Params(json!({"params": {"n": 3, "s": "abc", "l": [3, 1, 2], "m": {"a": {"b": 5}}}}));
    painless::parse(s, &["params"], &["twice"]).and_then(|s| s.run(&host)).map(|v| v.json())
}

fn ruby(s: &str) -> Result<Value, String> {
    let host = Params(json!({"params": {"n": 3, "s": "abc", "l": [3, 1, 2], "m": {"a": {"b": 5}}}}));
    ruby::parse(s, &["params"]).and_then(|s| s.run(&host)).map(|v| v.json())
}

#[track_caller]
fn all(f: fn(&str) -> Result<Value, String>, cases: &[(&str, Value)]) {
    for (s, want) in cases {
        match f(s) {
            Ok(v) => assert_eq!(v, *want, "{s}"),
            Err(e) => panic!("{s}\n{e}"),
        }
    }
}

#[track_caller]
fn errors(f: fn(&str) -> Result<Value, String>, cases: &[(&str, &str)]) {
    for (s, want) in cases {
        match f(s) {
            Ok(v) => panic!("{s} gave {v}"),
            Err(e) => assert!(e.contains(want), "{s}: {e}"),
        }
    }
}

#[test]
fn painless_expressions() {
    all(
        painless,
        &[
            ("1 + 2 * 3", json!(7)),
            ("7 / 2", json!(3)),
            ("-7 / 2", json!(-3)),
            ("-7 % 3", json!(-1)),
            ("7 / 2.0", json!(3.5)),
            ("double x = 7; x / 2", json!(3.5)),
            ("(int) 3.9 + (int) -3.9", json!(0)),
            ("(double) 1 / 4", json!(0.25)),
            ("1 << 4 | 3", json!(19)),
            ("'a' + 1 + 2.5 + null + true", json!("a12.5nulltrue")),
            ("1 + 2 + 'a'", json!("3a")),
            ("params.n > 2 && params['s'] == \"abc\" ? 'yes' : 'no'", json!("yes")),
            ("params.m.a.b + params.m['a']['b']", json!(10)),
            ("params.nope?.a?.b", Value::Null),
            ("params.nope ?: 'd'", json!("d")),
            ("params.nope == null", json!(true)),
            ("!(params.n < 2) || false", json!(true)),
            ("params.s instanceof String && !(params.n instanceof String)", json!(true)),
            ("'foo bar' =~ /o\\sb/", json!(true)),
            ("'foo bar' ==~ /o\\sb/", json!(false)),
            ("'foo bar' ==~ /f.*r/", json!(true)),
            ("1 == 1.0", json!(true)),
            ("twice(4) + 1", json!(9.0)),
            ("0x1F + 1L", json!(32)),
            ("~5 ^ 3", json!(-7)),
        ],
    );
}

#[test]
fn painless_statements() {
    all(
        painless,
        &[
            ("int s = 0; for (int i = 0; i < 5; i++) { if (i == 3) continue; s += i } return s", json!(7)),
            ("def s = 0; for (def x : params.l) s += x; s", json!(6)),
            ("def s = 0; for (x in params.l) { s += x } s", json!(6)),
            ("int i = 0; while (true) { if (++i > 4) break; } i", json!(5)),
            ("int i = 10; do { i++ } while (i < 5); return i;", json!(11)),
            ("int f(int n) { return n < 2 ? 1 : n * f(n - 1); } f(5)", json!(120)),
            ("def l = [3, 1, 2]; l.sort((a, b) -> b - a); return l", json!([3, 2, 1])),
            ("params.l.stream().filter(x -> x > 1).map(x -> x * 10).collect(Collectors.toList())", json!([30, 20])),
            ("params.l.stream().map(String::valueOf).collect(Collectors.joining('-'))", json!("3-1-2")),
            ("params.l.stream().mapToInt(Integer::intValue).sum()", json!(6)),
            ("def m = ['a': 1, 'b': [1, 2]]; m.c = m.a + 1; m.b.add(3); m.remove('a'); m", json!({"b": [1, 2, 3], "c": 2})),
            ("Map m = new HashMap(); m.put('x', 1); m['y'] = 2; m.size() + m.getOrDefault('z', 5)", json!(7)),
            ("def t = 0; for (def e : params.m.a.entrySet()) { t += e.getValue(); t += e.key.length() } t", json!(6)),
            ("def l = new ArrayList(); l.add('a'); l.addAll(['b', 'c']); l.removeIf(x -> x == 'b'); l", json!(["a", "c"])),
            ("def m = [:]; for (def w : ['a', 'b', 'a']) { m.merge(w, 1, (x, y) -> x + y) } m", json!({"a": 2, "b": 1})),
            ("def m = [:]; m.computeIfAbsent('k', k -> []).add(7); m", json!({"k": [7]})),
            ("try { return 1 / 0 } catch (ArithmeticException e) { return e.getMessage() }", json!("/ by zero")),
            ("try { throw new RuntimeException('no') } catch (Exception e) { return e.message }", json!("no")),
            ("StringBuilder b = new StringBuilder(); b.append('x').append(1); b.toString()", json!("x1")),
            ("int[] a = new int[3]; a[1] = 5; a", json!([0, 5, 0])),
            ("def x = 1, y = 2; x + y", json!(3)),
            ("Matcher m = /(\\d+)-(\\d+)/.matcher('a 10-20'); if (m.find()) { return m.group(1) + m.group(2) } return ''", json!("1020")),
            ("/* a */ return 1 // b", json!(1)),
        ],
    );
}

#[test]
fn painless_library() {
    all(
        painless,
        &[
            ("Math.max(1, 2.5) + Math.abs(-3) + Math.floor(2.7)", json!(7.5)),
            ("Math.round(2.5)", json!(3)),
            ("'Hello World'.substring(6).toLowerCase()", json!("world")),
            ("'a,b,,c'.splitOnToken(',')", json!(["a", "b", "", "c"])),
            ("/,/.split('a,b')", json!(["a", "b"])),
            ("'abc'.indexOf('c') + 'abc'.lastIndexOf('z')", json!(1)),
            ("'x-1'.replace('-', '+')", json!("x+1")),
            ("'a1b22'.replaceAll(/\\d+/, m -> '<' + m.group() + '>')", json!("a<1>b<22>")),
            ("Integer.parseInt('42') + Long.parseLong('1')", json!(43)),
            ("Double.parseDouble('1.5')", json!(1.5)),
            ("String.join('|', ['a', 'b'])", json!("a|b")),
            ("String.format('%05.1f %s %d', [3.14159, 'x', 5])", json!("003.1 x 5")),
            ("ZonedDateTime.parse('2024-03-05T10:20:30Z').getHour()", json!(10)),
            ("Instant.ofEpochMilli(0L).plusDays(1).toEpochMilli()", json!(86_400_000)),
            ("ZonedDateTime.parse('2024-03-05T10:20:30Z').plusMonths(1).getMonthValue()", json!(4)),
            ("ZonedDateTime.parse('2024-03-05T10:20:30Z').getMonth()", json!("MARCH")),
            ("def d = ZonedDateTime.parse('2024-03-05T10:20:30Z').dayOfWeek; d.value + d.toString() + d.plus(6) + (d == DayOfWeek.TUESDAY)", json!("2TUESDAYMONDAYtrue")),
            ("ZonedDateTime.parse('2024-03-05T10:20:30Z').getDayOfWeekEnum().getDisplayName(TextStyle.SHORT, Locale.ROOT)", json!("Tue")),
            ("ZonedDateTime.parse('2024-07-01T00:30:00Z').withZoneSameInstant(ZoneId.of('Europe/Paris')).format(DateTimeFormatter.ofPattern('yyyy-MM-dd HH:mm'))", json!("2024-07-01 02:30")),
            ("ChronoUnit.HOURS.between(Instant.ofEpochMilli(0), Instant.ofEpochMilli(7200000))", json!(2)),
            ("ZonedDateTime.parse('2024-03-05T10:20:30Z').dayOfWeekEnum.value", json!(2)),
            ("def l = [3, 1, 2]; Collections.sort(l); l[0] + l.get(2)", json!(4)),
            ("Integer.MAX_VALUE", json!(2_147_483_647)),
            ("'abc'.contains('b') && 'abc'.startsWith('a')", json!(true)),
            ("'YWJj'.decodeBase64() + 'abc'.encodeBase64()", json!("abcYWJj")),
            ("Objects.equals(null, null)", json!(true)),
        ],
    );
}

#[test]
fn mistakes_are_found_before_running() {
    errors(
        painless,
        &[
            ("x + 1", "cannot resolve symbol [x]"),
            ("params.l.frobnicate()", "unknown or unsupported method [frobnicate]"),
            ("foo(1)", "unknown call [foo]"),
            ("return 1 +", "expected"),
            ("if (true) { 1", "'}' is missing"),
            ("new Socket()", "Socket"),
            ("'abc", "without an end"),
            ("1 = 2", "cannot assign"),
        ],
    );
    errors(
        ruby,
        &[
            ("foo + 1", "undefined variable or method 'foo'"),
            ("params.system('ls')", "unsupported method 'system'"),
            ("`ls`", "did not expect"),
            ("File.read('/etc/passwd')", "File is not available"),
            ("require 'net/http'", "not available"),
            ("$stdout", "global variables"),
            ("if true\n 1", "'end' is missing"),
            ("x = 5\ny = z", "line 2"),
            ("eval('1')", "undefined"),
        ],
    );
}

#[test]
fn limits() {
    errors(
        painless,
        &[
            ("while (true) {}", "too long"),
            ("def s = 'aaaaaaaa'; while (true) { s = s + s }", "too much memory"),
            ("def l = []; while (true) { l.add(1) }", "too"),
            ("int f(int n) { return f(n) } f(1)", "too deeply"),
            ("try { while (true) {} } catch (Exception e) { return 1 }", "too long"),
            (&("(".repeat(5000) + "1"), "too many brackets"),
            (&("!".repeat(5000) + "true"), "too many brackets"),
            (&("[".repeat(5000)), "too many brackets"),
            ("null + 1", "null"),
            ("params.nope.x", "null"),
            ("[1][5]", "out of bounds"),
            ("if (1) { 2 }", "condition"),
        ],
    );
    errors(
        ruby,
        &[
            ("loop do end", "too long"),
            ("'a' * 1000000000", "too much memory"),
            ("(1..1000000000).to_a", "too much memory"),
            ("nil + 1", "null"),
            ("'a' + 1", "cannot combine"),
            (&("[".repeat(5000)), "too many brackets"),
        ],
    );
}

#[test]
fn ruby_expressions() {
    all(
        ruby,
        &[
            ("7 / 2 + -7 / 2", json!(-1)),
            ("-7 % 3", json!(2)),
            ("2 ** 10", json!(1024)),
            ("\"a#{1 + 1}b#{params['s']}\"", json!("a2babc")),
            ("'a#{1}'", json!("a#{1}")),
            ("nil || 'x'", json!("x")),
            ("0 ? 1 : 2", json!(1)),
            ("params['n'] > 2 && !params['zz'] ? 'yes' : 'no'", json!("yes")),
            ("x = 5\nx += 1 if x == 5\nx", json!(6)),
            ("a, b = 1, 2\na, b = b, a\n[a, b]", json!([2, 1])),
            ("a = [1, 2]\na << 3\na", json!([1, 2, 3])),
            ("s = 'x'\ns << 'y'\ns", json!("xy")),
            ("s = ' x '\ns.strip!\ns", json!("x")),
            ("h = { 'a' => 1, b: 2, 'c-d': 3 }\nh['e'] = 4\nh", json!({"a": 1, "b": 2, "c-d": 3, "e": 4})),
            ("h = {}\nh['x'] ||= 5\nh['x'] ||= 6\nh['x']", json!(5)),
            ("if 'foo=12' =~ /(\\w+)=(\\d+)/\n $1 + $2\nend", json!("foo12")),
            ("'k: v'[/(\\w+): (\\w+)/, 2]", json!("v")),
            ("'abcdef'[1..3] + 'abcdef'[-2..-1] + 'abcdef'[0, 2] + 'abcdef'[1...-1]", json!("bcdefabbcde")),
            ("case 5\nwhen 1, 2 then 'low'\nwhen 3..9 then 'mid'\nelse 'high'\nend", json!("mid")),
            ("case 'x1'\nwhen /^y/ then 1\nwhen String then 2\nend", json!(2)),
            ("unless false then 1 else 2 end", json!(1)),
            ("Integer('5') + '7up'.to_i + 'x'.to_i + '3.7'.to_f", json!(15.7)),
            ("begin\n Integer('x')\nrescue => e\n 'bad'\nend", json!("bad")),
            ("x = Integer('x') rescue -1\nx", json!(-1)),
            ("params&.dig('m', 'a', 'b')", json!(5)),
            ("%w[a b].include?('a') and not false", json!(true)),
            ("[1, [2, [3]]].flatten.sum", json!(6)),
            ("(1..4).to_a.each_slice(2).to_a", json!([[1, 2], [3, 4]])),
            ("'%.2f|%5s|%-3d|' % [1.234, 'ab', 7]", json!("1.23|   ab|7  |")),
            ("format('%03d', 7)", json!("007")),
            ("3.7.floor + 3.2.ceil + 3.14159.round(2)", json!(10.14)),
            ("1_000 + 0x10", json!(1016)),
            ("params['s'].nil? ? 1 : params['s'].length", json!(3)),
        ],
    );
}

#[test]
fn ruby_blocks() {
    all(
        ruby,
        &[
            ("[3, 1, 2].sort.map { |x| x * 2 }.select { |x| x > 2 }", json!([4, 6])),
            ("t = 0\n[1, 2, 3].each do |x|\n  next if x == 2\n  t += x\nend\nt", json!(4)),
            ("{ 'a' => 1, 'b' => 2 }.map { |k, v| \"#{k}#{v}\" }.join('-')", json!("a1-b2")),
            ("h = {}\n{ 'a' => 1 }.each { |k, v| h[k.upcase] = v }\nh", json!({"A": 1})),
            ("%w[x y].each_with_index.to_a rescue 0", json!(0)),
            ("r = []\n%w[x y].each_with_index { |v, i| r << \"#{i}#{v}\" }\nr", json!(["0x", "1y"])),
            ("[1, 2, 3].inject(:+) + [1, 2, 3].reduce(10) { |a, b| a + b }", json!(22)),
            ("%w[bb a].sort_by { |x| x.length }.first", json!("a")),
            ("['1', '2'].map(&:to_i)", json!([1, 2])),
            ("{ 'a' => 1, 'b' => nil }.reject { |k, v| v.nil? }", json!({"a": 1})),
            ("'a=1&b=2'.split('&').map { |p| p.split('=') }.to_h", json!({"a": "1", "b": "2"})),
            ("'x1y22'.scan(/\\d+/).map(&:to_i).max", json!(22)),
            ("'x1y2'.gsub(/\\d/) { |d| (d.to_i + 1).to_s }", json!("x2y3")),
            ("'john smith'.gsub(/(\\w+) (\\w+)/, '\\2 \\1')", json!("smith john")),
            ("def add(a, b = 2)\n  a + b\nend\nadd(1) + add(1, 1)", json!(5)),
            ("def f(x)\n  return 'neg' if x < 0\n  'pos'\nend\nf(-1) + f(1)", json!("negpos")),
            ("i = 0\nwhile i < 5 do\n i += 1\nend\ni", json!(5)),
            ("i = 0\nuntil i == 5\n i += 1\nend\ni", json!(5)),
            ("i = 0\nloop do\n i += 1\n break if i > 3\nend\ni", json!(4)),
            ("[[1, 2], [3, 4]].each_with_object({}) { |(a, b), h| h[a] = b }", json!({"1": 2, "3": 4})),
            ("[1, 2, 3, 4].group_by { |x| x % 2 }", json!({"1": [1, 3], "0": [2, 4]})),
            ("[1, 2].any? { |x| x > 1 } && [1, 2].all?(Integer) && [nil].none?", json!(true)),
            ("3.times { |i| }\n5.downto(3) { |i| }\n1", json!(1)),
            ("x = if params['n'] == 3\n  'three'\nelsif false\n  'x'\nelse\n  'other'\nend\nx", json!("three")),
            ("[1, 2]\n  .map { |x| x + 1 }\n  .sum", json!(5)),
            ("begin\n  raise ArgumentError, 'boom'\nrescue ArgumentError => e\n  e.message\nensure\n  1\nend", json!("boom")),
        ],
    );
}

#[test]
fn ruby_library() {
    all(
        ruby,
        &[
            ("JSON.parse('{\"a\": [1]}')['a'][0]", json!(1)),
            ("{ 'a' => [1, nil] }.to_json", json!("{\"a\":[1,null]}")),
            ("Time.at(0).utc.strftime('%Y-%m-%d %H:%M:%S.%L')", json!("1970-01-01 00:00:00.000")),
            ("(Time.parse('2024-01-01T00:01:00Z') - Time.parse('2024-01-01T00:00:00Z')).to_i", json!(60)),
            ("Time.parse('2024-01-01T10:00:00+02:00').utc.hour", json!(8)),
            ("(Time.at(0) + 90).to_i", json!(90)),
            ("Base64.strict_encode64('ab') + Digest::SHA256.hexdigest('')[0, 4]", json!("YWI=e3b0")),
            ("URI.decode_www_form_component('a%20b+c')", json!("a b c")),
            ("Math.sqrt(16).to_i", json!(4)),
            ("'Hello'.tr('a-y', 'b-z') + 'x'.ord.to_s + 65.chr", json!("Hfmmp120A")),
            ("5.clamp(1, 3) + 10.divmod(3).last", json!(4)),
            ("'a-b_c'.split(/[-_]/)", json!(["a", "b", "c"])),
            ("' a  b '.split", json!(["a", "b"])),
            ("'x'.is_a?(String) && 1.is_a?(Integer) && [].is_a?(Array) && !nil.is_a?(Hash)", json!(true)),
        ],
    );
}

/// What the parsers accept as a method is what the interpreter knows.
#[test]
fn method_list_is_complete() {
    let r = regex::Regex::new(r#"(?m)^\s*\(?((?:"[^"\n]*"\s*\|?\s*)+)(?:,[^\n]*)?(?:=>|\n|,)"#).unwrap();
    let name = regex::Regex::new(r#""([a-zA-Z_]{2,}\??)""#).unwrap();
    let mut code = BTreeSet::new();
    let times = include_str!("times.rs");
    let end = times.find("/// The functions of Java's classes").unwrap();
    for src in [include_str!("methods.rs"), &times[times.find("fn method").unwrap()..end]] {
        for c in r.captures_iter(src) {
            code.extend(name.captures_iter(&c[1]).map(|c| c[1].to_string()));
        }
    }
    // Parts of names and classes begin with a capital letter, and the last one is a function of a class.
    code.retain(|n| !n.starts_with(char::is_uppercase) && n != "ofPattern");
    let missing: Vec<_> = code.iter().filter(|n| !methods::is_known(n)).collect();
    assert!(missing.is_empty(), "add to methods.txt: {missing:?}");
    assert!(code.len() > 250);
}

/// Each of these once ended the whole server, or kept it busy for ever.
#[test]
fn no_script_takes_the_server_down() {
    let long = |a: &str, n: usize, b: &str| format!("{a}{}", b.repeat(n));
    let deep = "too long|too deeply|too many brackets";
    let shared = "for(int i=0;i<40;i++){l=[l,l]}";
    for (s, want) in [
        (long("1", 20_000, "+1"), deep),
        (long("def a=[1]; return a", 20_000, "[0]"), deep),
        (long("return ''", 9_000, ".trim()"), deep),
        (long("def a=1; return a", 9_000, "==1||a"), deep),
        (format!("def f(def n) {{ return {} + f(n) }} f(1)", long("1", 900, "+1")), "too deeply"),
        ("def l=[]; l.add(l)".into(), "into itself"),
        ("def l=[], m=[l]; l.add(m)".into(), "into itself"),
        ("def l=[]; l.addAll([1, [l]])".into(), "into itself"),
        ("def l=[1]; l[0]=[l]".into(), "into itself"),
        ("def m=[:]; m.a=[m]".into(), "into itself"),
        ("def m=[:]; m.putAll(['x': [m]])".into(), "into itself"),
        ("def m=[:]; m.computeIfAbsent('a', k -> [m])".into(), "into itself"),
        (format!("def l=[1]; {shared} return l.toString().length()"), "too"),
        (format!("def l=[1]; {shared} return l"), "too large|too long"),
        (format!("def l=[1]; {shared} return l.flatten().size()"), "too"),
        (format!("def l=[1]; {shared} def a=l; l=[1]; {shared} return a==l"), "too long"),
        (
            format!("def l=[1]; {shared} def a=l; l=[1]; {shared} return [[a, l]].contains([l, a])"),
            "too long",
        ),
        (
            "def s='x'; for(int i=0;i<24;i++){s+=s} def l=[]; for(int i=0;i<9999;i++){l.add(s)} return l"
                .into(),
            "too large|too long",
        ),
    ] {
        let Err(e) = painless(&s) else { panic!("{}", &s[..s.len().min(80)]) };
        assert!(want.split('|').any(|w| e.contains(w)), "{e}: {}", &s[..s.len().min(80)]);
    }
    for (s, want) in [
        (long("1", 20_000, " + 1"), deep),
        (long("2", 20_000, "**2"), deep),
        (long("", 9_000, "not ") + "1", deep),
        (long("x = 1", 9_000, " if 1"), deep),
        (long("1", 9_000, " and 1"), deep),
        ("l = []; l << l".into(), "into itself"),
        ("l = []; l << [1, {'a' => l}]".into(), "into itself"),
        ("l = [1]; l.map! { |x| l }".into(), "into itself"),
        ("l = [1]; l.unshift(l)".into(), "into itself"),
        ("l = [1]; 40.times { l = [l, l] }; l.to_s".into(), "too"),
    ] {
        let Err(e) = ruby(&s) else { panic!("{}", &s[..s.len().min(80)]) };
        assert!(want.split('|').any(|w| e.contains(w)), "{e}: {}", &s[..s.len().min(80)]);
    }
    // Lists in lists in lists are fine as long as nobody needs all of it.
    assert_eq!(painless("def l=[]; for(int i=0;i<200000;i++){l=[l]} return 1"), Ok(json!(1)));
    assert_eq!(
        painless("def l=[]; for(int i=0;i<200000;i++){l=Collections.singletonList(l)} return l.size()"),
        Ok(json!(1))
    );
    // Long lists are no long expressions.
    let l = format!("[{}].size()", vec!["1+1"; 3000].join(","));
    assert_eq!(painless(&l), Ok(json!(3000)));
    assert_eq!(ruby(&l), Ok(json!(3000)));
    let s = "def x=1; x=x+1;".to_string() + &"x=x+1;".repeat(3000) + "return x";
    assert_eq!(painless(&s), Ok(json!(3002)));
    // Much more of the stack is needed without optimization.
    let n = if cfg!(debug_assertions) { 50 } else { 900 };
    assert_eq!(painless(&(long("1", n, "+1"))), Ok(json!(n + 1)));
}
