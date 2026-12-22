CREATE INDEX library_files_object_keys ON library_files_details (file_id) INCLUDE (value)
    WHERE key='object_key' AND ordinal=0;
