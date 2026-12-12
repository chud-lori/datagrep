package main

import (
	"errors"
	"strconv"
	"strings"
)

// Mirrors crates/datagrep-lang/src/etcd.rs, so the command the safety gate classified is the one that runs.

type arg struct {
	value  string
	quoted bool
}

func isSpace(b byte) bool {
	return b == ' ' || b == '\t' || b == '\n' || b == '\r' || b == '\f'
}

func utf8Len(b byte) int {
	switch {
	case b&0x80 == 0:
		return 1
	case b&0xe0 == 0xc0:
		return 2
	case b&0xf0 == 0xe0:
		return 3
	}
	return 4
}

func hexNibble(b byte) (byte, bool) {
	switch {
	case b >= '0' && b <= '9':
		return b - '0', true
	case b >= 'a' && b <= 'f':
		return b - 'a' + 10, true
	case b >= 'A' && b <= 'F':
		return b - 'A' + 10, true
	}
	return 0, false
}

var errQuote = errors.New("unterminated quote")

// char appends the character at s[i:] and returns the index after it, refusing a split character.
func char(out *strings.Builder, s string, i int) (int, error) {
	n := utf8Len(s[i])
	if i+n > len(s) {
		return 0, errors.New("broken character")
	}
	out.WriteString(s[i : i+n])
	return i + n, nil
}

func tokenize(line string) ([]arg, error) {
	var out []arg
	i := 0
	for i < len(line) {
		if isSpace(line[i]) {
			i++
			continue
		}
		var value strings.Builder
		quoted := false
		var err error
		for i < len(line) && !isSpace(line[i]) {
			switch line[i] {
			case '"':
				quoted = true
				i++
			dq:
				for {
					if i >= len(line) {
						return nil, errQuote
					}
					switch {
					case line[i] == '"':
						i++
						break dq
					case line[i] == '\\' && i+1 < len(line):
						i, err = escape(&value, line, i+1)
						if err != nil {
							return nil, err
						}
					default:
						if i, err = char(&value, line, i); err != nil {
							return nil, err
						}
					}
				}
			case '\'':
				quoted = true
				i++
			sq:
				for {
					if i >= len(line) {
						return nil, errQuote
					}
					switch {
					case line[i] == '\'':
						i++
						break sq
					case line[i] == '\\' && i+1 < len(line) && (line[i+1] == '\\' || line[i+1] == '\''):
						value.WriteByte(line[i+1])
						i += 2
					default:
						if i, err = char(&value, line, i); err != nil {
							return nil, err
						}
					}
				}
			default:
				if i, err = char(&value, line, i); err != nil {
					return nil, err
				}
			}
		}
		out = append(out, arg{value: value.String(), quoted: quoted})
	}
	return out, nil
}

// escape reads the escape after a backslash at s[i-1] and returns the index after it.
func escape(out *strings.Builder, s string, i int) (int, error) {
	b := s[i]
	switch b {
	case 'n':
		out.WriteByte('\n')
	case 'r':
		out.WriteByte('\r')
	case 't':
		out.WriteByte('\t')
	case 'b':
		out.WriteByte('\b')
	case 'a':
		out.WriteByte('\a')
	case 'x':
		if i+2 < len(s) {
			hi, ok1 := hexNibble(s[i+1])
			lo, ok2 := hexNibble(s[i+2])
			if ok1 && ok2 {
				out.WriteRune(rune(hi<<4 | lo))
				return i + 3, nil
			}
		}
		out.WriteByte('x')
	default:
		// The classifier cannot read a backslash before a multi-byte character either.
		if b >= 0x80 {
			return 0, errors.New("a backslash before a non-ASCII character")
		}
		out.WriteByte(b)
	}
	return i + 1, nil
}

// commands splits text as the classifier does: one per line outside quotes, `#` lines dropped.
func commands(text string) []string {
	var out []string
	emit := func(s string) {
		s = strings.TrimSpace(s)
		if s != "" && !strings.HasPrefix(s, "#") {
			out = append(out, s)
		}
	}
	start := 0
	var quote byte
	for i := 0; i < len(text); {
		b := text[i]
		switch {
		case quote != 0 && b == '\\' && i+1 < len(text):
			i += 2
		case quote != 0 && b == quote:
			quote = 0
			i++
		case quote != 0:
			i++
		case b == '"' || b == '\'':
			quote = b
			i++
		case b == '\n':
			emit(text[start:i])
			i++
			start = i
		default:
			i++
		}
	}
	if start < len(text) {
		emit(text[start:])
	}
	return out
}

type end int

const (
	endKey end = iota
	endPrefix
	endFromKey
	endBefore
)

type keyRange struct {
	key    string
	end    end
	before string
	// Only get takes these.
	keysOnly bool
	limit    int64
	rev      int64
}

func asciiLower(s string) string {
	b := []byte(s)
	for i, c := range b {
		if c >= 'A' && c <= 'Z' {
			b[i] = c + 32
		}
	}
	return string(b)
}

func isFlag(a arg) bool { return !a.quoted && strings.HasPrefix(a.value, "--") }

// parseRange accepts what the classifier accepts and nothing else.
func parseRange(args []arg, flags, valueFlags []string) (keyRange, bool) {
	var r keyRange
	var positional []string
	prefix, fromKey := false, false
	for _, a := range args {
		if !isFlag(a) {
			positional = append(positional, a.value)
			continue
		}
		name, value, hasValue := strings.Cut(a.value, "=")
		switch {
		case !hasValue && contains(flags, name):
			prefix = prefix || name == "--prefix"
			fromKey = fromKey || name == "--from-key"
			r.keysOnly = r.keysOnly || name == "--keys-only"
		case hasValue && contains(valueFlags, name) && value != "" && digits(value):
			n, err := strconv.ParseInt(value, 10, 64)
			if err != nil {
				return keyRange{}, false
			}
			if name == "--limit" {
				r.limit = n
			} else {
				r.rev = n
			}
		default:
			return keyRange{}, false
		}
	}
	switch {
	case len(positional) == 1 && !prefix && !fromKey:
		r.end = endKey
	case len(positional) == 1 && prefix && !fromKey:
		r.end = endPrefix
	case len(positional) == 1 && !prefix && fromKey:
		r.end = endFromKey
	case len(positional) == 2 && !prefix && !fromKey && positional[1] == "":
		r.end = endKey
	case len(positional) == 2 && !prefix && !fromKey && positional[1] == "\x00":
		r.end = endFromKey
	case len(positional) == 2 && !prefix && !fromKey:
		r.end, r.before = endBefore, positional[1]
	default:
		return keyRange{}, false
	}
	r.key = positional[0]
	return r, true
}

func contains(set []string, s string) bool {
	for _, x := range set {
		if x == s {
			return true
		}
	}
	return false
}

func digits(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return true
}

var (
	getFlags      = []string{"--prefix", "--from-key", "--keys-only"}
	getValueFlags = []string{"--limit", "--rev"}
	delFlags      = []string{"--prefix", "--from-key"}
)
