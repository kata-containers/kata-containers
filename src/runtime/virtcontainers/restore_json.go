package virtcontainers

import (
	"encoding/json"
	"fmt"
	"reflect"
	"strings"
)

// validateExactRestoreKeys checks the JSON tags of the concrete declaration
// schema, before encoding/json's case-insensitive struct field matching. It is
// used only for these non-embedded struct/slice schemas; duplicate raw keys are
// independently rejected by the token pass. Errors never include input values.
func validateExactRestoreKeys(raw []byte, schema reflect.Type) error {
	switch schema.Kind() {
	case reflect.Struct:
		var object map[string]json.RawMessage
		if err := json.Unmarshal(raw, &object); err != nil {
			return fmt.Errorf("invalid restore object")
		}
		fields := make(map[string]reflect.Type, schema.NumField())
		for i := 0; i < schema.NumField(); i++ {
			field := schema.Field(i)
			name := strings.Split(field.Tag.Get("json"), ",")[0]
			fields[name] = field.Type
		}
		for key, value := range object {
			field, ok := fields[key]
			if !ok {
				return fmt.Errorf("non-exact restore schema key")
			}
			if err := validateExactRestoreKeys(value, field); err != nil {
				return err
			}
		}
	case reflect.Slice:
		var items []json.RawMessage
		if err := json.Unmarshal(raw, &items); err != nil {
			return fmt.Errorf("invalid restore array")
		}
		for _, item := range items {
			if err := validateExactRestoreKeys(item, schema.Elem()); err != nil {
				return err
			}
		}
	}
	return nil
}
