package main

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/pkg/browser"
	sf "github.com/snowflakedb/gosnowflake/v2"

	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func params(auth, password string) wire.ConnectParams {
	cfg := map[string]any{"account": "myorg-acct", "user": "alice", "database": "analytics", "schema": "public", "warehouse": "wh", "role": "analyst"}
	if auth != "" {
		cfg["authenticator"] = auth
	}
	p := wire.ConnectParams{Config: cfg, Secrets: map[string]secret.Secret{}}
	if password != "" {
		p.Secrets["password"] = secret.New(password)
	}
	return p
}

func wantConfigError(t *testing.T, err error, mustNotContain ...string) {
	t.Helper()
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindConfig {
		t.Fatalf("want a config error, got %v", err)
	}
	for _, s := range mustNotContain {
		if strings.Contains(err.Error(), s) {
			t.Fatalf("%q leaked into %v", s, err)
		}
	}
}

func TestPasswordSignInIsHTTPSToTheAccountAndCachesNothing(t *testing.T) {
	cfg, err := snowflakeConfig(params("", "pw-secret-81"))
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Authenticator != sf.AuthTypeSnowflake || cfg.Password != "pw-secret-81" || cfg.PrivateKey != nil {
		t.Fatalf("auth %v", cfg.Authenticator)
	}
	if cfg.Host != "" || cfg.Protocol != "" || cfg.Port != 0 {
		t.Fatalf("the engine chose the endpoint itself: %q %q %d", cfg.Protocol, cfg.Host, cfg.Port)
	}
	if cfg.DisableOCSPChecks || cfg.Transporter != nil || cfg.TLSConfigName != tlsName {
		t.Fatal("certificate checks were changed")
	}
	if cfg.ClientStoreTemporaryCredential != sf.ConfigBoolFalse || cfg.ClientRequestMfaToken != sf.ConfigBoolFalse {
		t.Fatal("tokens would be cached in the keychain")
	}
	if cfg.Account != "myorg-acct" || cfg.Database != "analytics" || cfg.Schema != "public" || cfg.Warehouse != "wh" || cfg.Role != "analyst" {
		t.Fatalf("%+v", cfg)
	}
	_, err = snowflakeConfig(params("snowflake", ""))
	wantConfigError(t, err)
}

func writeKey(t *testing.T, block *pem.Block) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "rsa_key.p8")
	if err := os.WriteFile(path, pem.EncodeToMemory(block), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestKeyPairReadsTheKeyFromThePathInTheSecret(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	der, _ := x509.MarshalPKCS8PrivateKey(key)
	path := writeKey(t, &pem.Block{Type: "PRIVATE KEY", Bytes: der})
	cfg, err := snowflakeConfig(params("SNOWFLAKE_JWT", path))
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Authenticator != sf.AuthTypeJwt || cfg.Password != "" || !cfg.PrivateKey.Equal(key) {
		t.Fatal("the key pair did not reach the driver")
	}
	pkcs1 := writeKey(t, &pem.Block{Type: "RSA PRIVATE KEY", Bytes: x509.MarshalPKCS1PrivateKey(key)})
	if _, err := snowflakeConfig(params("snowflake_jwt", pkcs1)); err != nil {
		t.Fatal(err)
	}
	encrypted := writeKey(t, &pem.Block{Type: "ENCRYPTED PRIVATE KEY", Bytes: []byte("x")})
	missing := filepath.Join(t.TempDir(), "secret-dir-17", "nope.p8")
	notPEM := writeKey(t, &pem.Block{Type: "PRIVATE KEY", Bytes: []byte("not a key 42")})
	for _, p := range []string{encrypted, missing, notPEM} {
		_, err := snowflakeConfig(params("snowflake_jwt", p))
		wantConfigError(t, err, p, "secret-dir-17", "not a key 42")
	}
	if _, err := snowflakeConfig(params("snowflake_jwt", encrypted)); !strings.Contains(err.Error(), "encrypted") {
		t.Fatalf("an encrypted key was not named as such: %v", err)
	}
	_, err = snowflakeConfig(params("snowflake_jwt", ""))
	wantConfigError(t, err)
}

func TestBrowserSignInTakesNoPasswordAndUnknownAuthenticatorsAreRefused(t *testing.T) {
	cfg, err := snowflakeConfig(params("externalbrowser", ""))
	if err != nil || cfg.Authenticator != sf.AuthTypeExternalBrowser {
		t.Fatalf("%v %v", cfg, err)
	}
	if cfg.ClientStoreTemporaryCredential != sf.ConfigBoolFalse {
		t.Fatal("the browser sign-in would cache its token in the keychain")
	}
	_, err = snowflakeConfig(params("externalbrowser", "pw-secret-81"))
	wantConfigError(t, err, "pw-secret-81")
	_, err = snowflakeConfig(params("okta", "pw-secret-81"))
	wantConfigError(t, err, "pw-secret-81")
	_, err = snowflakeConfig(wire.ConnectParams{Config: map[string]any{"user": "alice"}})
	wantConfigError(t, err)
}

func TestTheBrowserHelperNeverWritesToTheProtocolPipe(t *testing.T) {
	if browser.Stdout != os.Stderr || browser.Stderr != os.Stderr {
		t.Fatal("the browser helper writes to stdout, which carries the protocol")
	}
}

func TestReadOnlyPassesOnlyStatementsThatRead(t *testing.T) {
	for _, stmt := range []string{"SELECT 1", "  with x as (select 1) select * from x", "show tables", "DESC TABLE t", "describe t", "EXPLAIN SELECT 1", "(SELECT 1)"} {
		if !readsOnly(stmt) {
			t.Errorf("%q refused", stmt)
		}
	}
	for _, stmt := range []string{"PUT file:///etc/passwd @~", "GET @~/x file:///tmp/", "REMOVE @~/x", "ALTER USER SET RSA_PUBLIC_KEY='x'", "USE ROLE sysadmin", "CALL p()", "EXECUTE IMMEDIATE 'x'", "INSERT INTO t VALUES (1)", "", "selectx"} {
		if readsOnly(stmt) {
			t.Errorf("%q passed", stmt)
		}
	}
	c := &sfConn{}
	c.readOnly.Store(true)
	_, _, err := c.Execute(context.Background(), wire.ExecuteParams{Text: "PUT file:///etc/passwd @~"}, nil)
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindQuery {
		t.Fatalf("got %v", err)
	}
}

// fakeGrants answers SHOW GRANTS from a table: "" holds the user's roles.
func fakeGrants(table map[string][]grant) func(context.Context, string) ([]grant, error) {
	return func(_ context.Context, role string) ([]grant, error) {
		g, ok := table[role]
		if !ok {
			return nil, errors.New("Insufficient privileges")
		}
		return g, nil
	}
}

func role(name string) grant { return grant{privilege: "USAGE", grantedOn: "ROLE", name: name} }

func TestTheRoleProbeFindsAWriteAnywhereTheUserCouldSwitchTo(t *testing.T) {
	reader := []grant{{"USAGE", "DATABASE", "ANALYTICS"}, {"USAGE", "SCHEMA", "ANALYTICS.PUBLIC"}, {"SELECT", "TABLE", "ANALYTICS.PUBLIC.T"}, {"USAGE", "WAREHOUSE", "WH"}}
	readOnly := map[string][]grant{"": {role("ANALYST")}, "PUBLIC": nil, "ANALYST": reader}
	if anyRoleCanWrite(context.Background(), fakeGrants(readOnly)) {
		t.Fatal("a role that only reads was taken for a writer")
	}
	for name, table := range map[string]map[string][]grant{
		"insert":          {"": {role("ANALYST")}, "PUBLIC": nil, "ANALYST": append(reader, grant{"INSERT", "TABLE", "T"})},
		"inherited":       {"": {role("ANALYST")}, "PUBLIC": nil, "ANALYST": append(reader, role("LOADER")), "LOADER": {{"OWNERSHIP", "TABLE", "T"}}},
		"second role":     {"": {role("ANALYST"), role("LOADER")}, "PUBLIC": nil, "ANALYST": reader, "LOADER": {{"CREATE TABLE", "SCHEMA", "S"}}},
		"public":          {"": {role("ANALYST")}, "PUBLIC": {{"UPDATE", "TABLE", "T"}}, "ANALYST": reader},
		"system role":     {"": {role("SYSADMIN")}, "PUBLIC": nil, "SYSADMIN": nil},
		"procedure":       {"": {role("ANALYST")}, "PUBLIC": nil, "ANALYST": append(reader, grant{"USAGE", "PROCEDURE", "P()"})},
		"stage":           {"": {role("ANALYST")}, "PUBLIC": nil, "ANALYST": append(reader, grant{"USAGE", "STAGE", "EXT"})},
		"database role":   {"": {role("ANALYST")}, "PUBLIC": nil, "ANALYST": append(reader, grant{"USAGE", "DATABASE_ROLE", "DB.R"})},
		"probe forbidden": {"": {role("ANALYST")}, "PUBLIC": nil},
		"no user grants":  {},
	} {
		if !anyRoleCanWrite(context.Background(), fakeGrants(table)) {
			t.Errorf("%s: a writer was taken for a reader", name)
		}
	}
	cycle := map[string][]grant{"": {role("A")}, "PUBLIC": nil, "A": {role("B")}, "B": {role("A")}}
	if anyRoleCanWrite(context.Background(), fakeGrants(cycle)) {
		t.Fatal("a role cycle was taken for a writer")
	}
}

func TestColumnTypesMapOntoLogicalTypes(t *testing.T) {
	for _, c := range []struct {
		native string
		scale  int64
		want   string
	}{
		{"FIXED", 0, wire.I64}, {"FIXED", 2, wire.Decimal}, {"NUMBER(38,0)", -1, wire.I64}, {"NUMBER(12,2)", -1, wire.Decimal},
		{"REAL", 0, wire.F64}, {"FLOAT", -1, wire.F64}, {"TEXT", 0, wire.Str}, {"VARCHAR(16777216)", -1, wire.Str},
		{"BOOLEAN", 0, wire.Bool}, {"BINARY", 0, wire.Bytes}, {"DATE", 0, wire.Date}, {"TIME(9)", -1, wire.Time},
		{"TIMESTAMP_NTZ", 9, wire.Timestamp}, {"TIMESTAMP_TZ(9)", -1, wire.Timestamp}, {"VARIANT", 0, wire.JSON},
		{"OBJECT", 0, wire.JSON}, {"ARRAY", 0, wire.JSON}, {"GEOGRAPHY", 0, wire.Str}, {"DECFLOAT", 0, wire.Decimal},
	} {
		if got := logicalFor(c.native, c.scale); got != c.want {
			t.Errorf("%s/%d: got %s, want %s", c.native, c.scale, got, c.want)
		}
	}
}

func TestCellsEncodeForTheirDeclaredType(t *testing.T) {
	at := time.Date(2024, 1, 1, 12, 0, 0, 0, time.FixedZone("", 7*3600))
	for _, c := range []struct {
		col  column
		v    any
		want string
	}{
		{column{"FIXED", wire.I64}, "42", `42`},
		{column{"FIXED", wire.I64}, "99999999999999999999", `{"$t":"str","v":"99999999999999999999"}`},
		{column{"FIXED", wire.Decimal}, "3.10", `"3.10"`},
		{column{"REAL", wire.F64}, "1.5", `1.5`},
		{column{"BOOLEAN", wire.Bool}, true, `true`},
		{column{"VARIANT", wire.JSON}, `{"a":1}`, `"{\"a\":1}"`},
		{column{"BINARY", wire.Bytes}, []byte("hi"), `"aGk="`},
		{column{"DATE", wire.Date}, time.Date(1970, 1, 3, 0, 0, 0, 0, time.UTC), `2`},
		{column{"TIMESTAMP_TZ", wire.Timestamp}, at, `{"us":1704085200000000,"tz":"+07:00"}`},
		{column{"TIMESTAMP_NTZ", wire.Timestamp}, at, `{"us":1704110400000000,"tz":"naive"}`},
		{column{"FIXED", wire.I64}, true, `{"$t":"str","v":"true"}`},
	} {
		b, _ := json.Marshal(encodeCell(c.col, c.v))
		if string(b) != c.want {
			t.Errorf("%s %v: got %s, want %s", c.col.native, c.v, b, c.want)
		}
	}
}

func TestSnowflakeErrorsMapToKinds(t *testing.T) {
	var we *wire.Error
	auth := connectError(context.Background(), &sf.SnowflakeError{Number: 390100, Message: "Incorrect username or password was specified."})
	if !errors.As(auth, &we) || we.Kind != wire.KindAuth {
		t.Fatalf("got %#v", auth)
	}
	q := queryError(context.Background(), &sf.SnowflakeError{Number: 2003, SQLState: "42S02", Message: "Object 'T' does not exist"})
	if !errors.As(q, &we) || we.Kind != wire.KindQuery || *we.Code != "42S02" {
		t.Fatalf("got %#v", q)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if c := queryError(ctx, errors.New("000604: SQL execution canceled")); !errors.As(c, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %#v", c)
	}
}
