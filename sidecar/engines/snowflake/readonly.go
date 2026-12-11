package main

import (
	"context"
	"strings"
)

type grant struct {
	privilege, grantedOn, name string
}

// Roles whose powers SHOW GRANTS does not spell out in full.
var systemRoles = map[string]bool{
	"ACCOUNTADMIN":  true,
	"ORGADMIN":      true,
	"SECURITYADMIN": true,
	"SYSADMIN":      true,
	"USERADMIN":     true,
}

// grants lists what a role holds; role "" lists the roles granted to the connected user, as USAGE on ROLE.
func (c *sfConn) grants(ctx context.Context, role string) ([]grant, error) {
	if role == "" {
		var user string
		if err := c.conn.QueryRowContext(ctx, "SELECT CURRENT_USER()").Scan(&user); err != nil {
			return nil, err
		}
		rows, err := show(ctx, c.conn, "SHOW GRANTS TO USER "+quote(user))
		if err != nil {
			return nil, err
		}
		out := make([]grant, len(rows))
		for i, r := range rows {
			out[i] = grant{privilege: "USAGE", grantedOn: "ROLE", name: r["role"]}
		}
		return out, nil
	}
	rows, err := show(ctx, c.conn, "SHOW GRANTS TO ROLE "+quote(role))
	if err != nil {
		return nil, err
	}
	out := make([]grant, len(rows))
	for i, r := range rows {
		out[i] = grant{privilege: r["privilege"], grantedOn: r["granted_on"], name: r["name"]}
	}
	return out, nil
}

// anyRoleCanWrite walks every role the user could switch to, PUBLIC included, and fails closed on any doubt.
func anyRoleCanWrite(ctx context.Context, grants func(context.Context, string) ([]grant, error)) bool {
	held, err := grants(ctx, "")
	if err != nil {
		return true
	}
	queue := append([]grant{{privilege: "USAGE", grantedOn: "ROLE", name: "PUBLIC"}}, held...)
	seen := map[string]bool{}
	for len(queue) > 0 {
		g := queue[0]
		queue = queue[1:]
		if g.privilege != "USAGE" || g.grantedOn != "ROLE" {
			if writes(g) {
				return true
			}
			continue
		}
		if seen[g.name] {
			continue
		}
		seen[g.name] = true
		if systemRoles[strings.ToUpper(g.name)] {
			return true
		}
		inherited, err := grants(ctx, g.name)
		if err != nil {
			return true
		}
		queue = append(queue, inherited...)
	}
	return false
}

// writes is false only for privileges that read; USAGE on a stage unloads to it, and on a procedure runs it.
func writes(g grant) bool {
	switch strings.ToUpper(g.privilege) {
	case "SELECT", "REFERENCES", "MONITOR", "READ":
		return false
	case "USAGE":
		switch strings.ToUpper(g.grantedOn) {
		case "DATABASE", "SCHEMA", "WAREHOUSE", "FILE_FORMAT":
			return false
		}
	}
	return true
}
